use chrono::Utc;
use fabrica_core::convergence::{MergeOriginMainResult, PrDiffSnapshot};
use fabrica_core::secret::{SecretRedactor, SecretString};
use fabrica_core::worktree::{
    ReapedWorktree, WorktreeHolder, WorktreeOwnerMetadata, WorktreePathError, WorktreeReapReason,
    agent_logins_match, issue_branch_name, parse_issue_number_from_branch,
    validate_worktree_base_dir,
};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use uuid::Uuid;

const HOLDER_METADATA_FILE: &str = "fabrica-holder";
const OWNER_METADATA_DIR: &str = "fabrica-worktrees";
const CLONE_SETUP_LOCK_FILE: &str = "fabrica-worktrees.lock";
const EPHEMERAL_BRANCH_MARKER: &str = "--fabrica-";

/// Default Git branch name used when no repository default branch is specified or discoverable.
pub const DEFAULT_BRANCH_NAME: &str = "main";

pub(crate) fn normalize_default_branch(default_branch: Option<&str>) -> &str {
    default_branch
        .map(str::trim)
        .filter(|b| !b.is_empty())
        .unwrap_or(DEFAULT_BRANCH_NAME)
}

pub(crate) fn origin_branch_ref(default_branch: &str) -> String {
    format!(
        "refs/remotes/origin/{}",
        normalize_default_branch(Some(default_branch))
    )
}

type PidLivenessFn = Arc<dyn Fn(u32) -> bool + Send + Sync>;

/// Callback that resolves a live Git authentication token (for example, an auto-refreshed
/// GitHub App installation token or `GH_TOKEN`) on demand for each remote Git operation.
pub type GitTokenProvider = Arc<dyn Fn() -> Result<Option<SecretString>, String> + Send + Sync>;

/// Checks whether `pid` currently corresponds to a live OS process without using `unsafe`.
///
/// Fail-safe: returns `true` on indeterminate errors so a live worktree is never mistakenly reaped.
pub fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    if pid == std::process::id() {
        return true;
    }
    is_pid_alive_os(pid)
}

#[cfg(unix)]
fn is_pid_alive_os(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        let proc_dir = PathBuf::from(format!("/proc/{pid}"));
        if !proc_dir.exists() {
            return false;
        }
        if let Ok(stat) = std::fs::read_to_string(proc_dir.join("stat"))
            && let Some(after_comm) = stat.rfind(')')
            && let Some(state) = stat[after_comm + 1..].split_whitespace().next()
        {
            return state != "Z" && state != "X";
        }
        true
    }

    #[cfg(not(target_os = "linux"))]
    {
        let Ok(output) = Command::new("/bin/kill")
            .args(["-0", &pid.to_string()])
            .env("LC_ALL", "C")
            .output()
        else {
            return true;
        };
        if output.status.success() {
            return true;
        }
        let stderr = String::from_utf8_lossy(&output.stderr).to_ascii_lowercase();
        // ESRCH ("no such process") means definitely dead; EPERM ("operation not permitted")
        // means alive under another user. Any other indeterminate error fails safe (alive).
        !stderr.contains("no such process")
    }
}

#[cfg(not(unix))]
fn is_pid_alive_os(_pid: u32) -> bool {
    true
}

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

    #[error("failed to resolve git authentication token: {0}")]
    AuthToken(String),
}

fn strip_copilot_env_vars<I>(cmd: &mut Command, env_keys: I)
where
    I: IntoIterator<Item = String>,
{
    for k in env_keys {
        if k == "COPILOT_GITHUB_TOKEN" || k.starts_with("COPILOT_PROVIDER_") {
            cmd.env_remove(&k);
        }
    }
}

pub(crate) fn scrubbed_git_command(repo_dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(repo_dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env_remove(fabrica_core::secret::TELEMETRY_READ_TOKEN_ENV);
    // Never leak Copilot credentials into Git subprocesses.
    strip_copilot_env_vars(&mut cmd, std::env::vars().map(|(k, _)| k));
    cmd
}

pub(crate) fn run_git_bytes(
    repo_dir: &Path,
    args: &[&str],
    gh_token: Option<&SecretString>,
) -> Result<Vec<u8>, WorktreeError> {
    let mut cmd = scrubbed_git_command(repo_dir);
    cmd.args(args);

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
        let script = "#!/bin/sh\ncase \"$1\" in\n  *Username*|*username*) printf '%s\\n' 'x-access-token' ;;\n  *) printf '%s\\n' \"$FABRICA_GIT_AUTH_TOKEN\" ;;\nesac\n";
        std::fs::write(&script_path, script)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o700))?;
        }
        cmd.env("GIT_ASKPASS", &script_path)
            .env("FABRICA_GIT_AUTH_TOKEN", token.expose())
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "credential.helper")
            .env("GIT_CONFIG_VALUE_0", "");
        _askpass_dir = Some(dir);
    }

    let output = cmd.output()?;
    if !output.status.success() {
        let stderr = redactor.redact(String::from_utf8_lossy(&output.stderr).trim());
        return Err(WorktreeError::GitCommand {
            args: args.iter().map(|s| (*s).to_string()).collect(),
            stderr,
        });
    }

    Ok(output.stdout)
}

fn run_git_with_token_raw(
    repo_dir: &Path,
    args: &[&str],
    gh_token: Option<&SecretString>,
) -> Result<String, WorktreeError> {
    Ok(String::from_utf8_lossy(&run_git_bytes(repo_dir, args, gh_token)?).into_owned())
}

pub(crate) fn run_git_with_token(
    repo_dir: &Path,
    args: &[&str],
    gh_token: Option<&SecretString>,
) -> Result<String, WorktreeError> {
    Ok(run_git_with_token_raw(repo_dir, args, gh_token)?
        .trim()
        .to_string())
}

fn run_git_raw(repo_dir: &Path, args: &[&str]) -> Result<String, WorktreeError> {
    run_git_with_token_raw(repo_dir, args, None)
}

pub(crate) fn run_git(repo_dir: &Path, args: &[&str]) -> Result<String, WorktreeError> {
    Ok(run_git_raw(repo_dir, args)?.trim().to_string())
}

/// Resolves the repository's default branch from local `refs/remotes/origin/HEAD`
/// (e.g. `refs/remotes/origin/master` -> `"master"`), falling back to `"main"`.
pub fn resolve_local_default_branch(repo_root: &Path) -> String {
    if let Ok(symref) = run_git(
        repo_root,
        &["symbolic-ref", "--quiet", "refs/remotes/origin/HEAD"],
    ) && let Some(branch) = symref.strip_prefix("refs/remotes/origin/")
        && !branch.trim().is_empty()
    {
        return branch.trim().to_string();
    }
    DEFAULT_BRANCH_NAME.to_string()
}

/// Refreshes `origin/<default_branch>` cleanly and returns its commit SHA.
pub fn refresh_origin_branch(
    repo_root: &Path,
    default_branch: &str,
) -> Result<String, WorktreeError> {
    refresh_origin_branch_with_token(repo_root, default_branch, None)
}

/// Refreshes `origin/<default_branch>` cleanly using an optional HTTPS token via ephemeral
/// `GIT_ASKPASS` and returns its commit SHA.
pub fn refresh_origin_branch_with_token(
    repo_root: &Path,
    default_branch: &str,
    gh_token: Option<&SecretString>,
) -> Result<String, WorktreeError> {
    let branch = normalize_default_branch(Some(default_branch));
    let remote_ref = origin_branch_ref(branch);
    run_git_with_token(repo_root, &["fetch", "origin", branch, "--prune"], gh_token)?;
    run_git(repo_root, &["rev-parse", &remote_ref])
}

/// Refreshes `origin/main` cleanly and returns its commit SHA.
pub fn refresh_origin_main(repo_root: &Path) -> Result<String, WorktreeError> {
    refresh_origin_main_with_token(repo_root, None)
}

/// Refreshes `origin/main` cleanly using an optional HTTPS token via ephemeral `GIT_ASKPASS`
/// and returns its commit SHA.
pub fn refresh_origin_main_with_token(
    repo_root: &Path,
    gh_token: Option<&SecretString>,
) -> Result<String, WorktreeError> {
    refresh_origin_branch_with_token(repo_root, DEFAULT_BRANCH_NAME, gh_token)
}

/// Ensures a PR commit SHA is present in the local repository object database by fetching
/// from `origin` (branch ref, `pull/<n>/head`, or direct SHA) after refreshing `origin/<default_branch>`.
pub fn fetch_pr_commit_for_branch(
    repo_root: &Path,
    default_branch: &str,
    pr_number: u64,
    head_sha: &str,
    head_ref: &str,
) -> Result<(), WorktreeError> {
    fetch_pr_commit_for_branch_with_token(
        repo_root,
        default_branch,
        pr_number,
        head_sha,
        head_ref,
        None,
    )
}

/// Ensures a PR commit SHA is present in the local repository object database by fetching
/// from `origin` using an optional HTTPS token via ephemeral `GIT_ASKPASS` after refreshing
/// `origin/<default_branch>`.
pub fn fetch_pr_commit_for_branch_with_token(
    repo_root: &Path,
    default_branch: &str,
    pr_number: u64,
    head_sha: &str,
    head_ref: &str,
    gh_token: Option<&SecretString>,
) -> Result<(), WorktreeError> {
    let _ = refresh_origin_branch_with_token(repo_root, default_branch, gh_token)?;
    ensure_pr_commit(repo_root, pr_number, head_sha, head_ref, gh_token)
}

pub(crate) fn ensure_pr_commit(
    repo_root: &Path,
    pr_number: u64,
    head_sha: &str,
    head_ref: &str,
    gh_token: Option<&SecretString>,
) -> Result<(), WorktreeError> {
    if !fabrica_core::attempt::is_valid_sha40(head_sha) {
        return Err(WorktreeError::InvariantViolation(
            "PR requires a full head SHA".into(),
        ));
    }
    let commit_spec = format!("{head_sha}^{{commit}}");
    if run_git(repo_root, &["cat-file", "-e", &commit_spec]).is_ok() {
        return Ok(());
    }

    if !head_ref.trim().is_empty() {
        let branch_refspec = format!("refs/heads/{head_ref}:refs/remotes/origin/{head_ref}");
        let _ = run_git_with_token(repo_root, &["fetch", "origin", &branch_refspec], gh_token);
        if run_git(repo_root, &["cat-file", "-e", &commit_spec]).is_ok() {
            return Ok(());
        }
    }

    let pr_ref = format!("pull/{pr_number}/head");
    let _ = run_git_with_token(repo_root, &["fetch", "origin", &pr_ref], gh_token);
    if run_git(repo_root, &["cat-file", "-e", &commit_spec]).is_ok() {
        return Ok(());
    }

    let _ = run_git_with_token(repo_root, &["fetch", "origin", head_sha], gh_token);
    run_git(repo_root, &["cat-file", "-e", &commit_spec]).map(|_| ())
}

/// Ensures a PR commit SHA is present in the local repository object database by fetching
/// from `origin` (branch ref, `pull/<n>/head`, or direct SHA) after refreshing `origin/main`.
pub fn fetch_pr_commit(
    repo_root: &Path,
    pr_number: u64,
    head_sha: &str,
    head_ref: &str,
) -> Result<(), WorktreeError> {
    fetch_pr_commit_with_token(repo_root, pr_number, head_sha, head_ref, None)
}

/// Ensures a PR commit SHA is present in the local repository object database by fetching
/// from `origin` using an optional HTTPS token via ephemeral `GIT_ASKPASS` after refreshing
/// `origin/main`.
pub fn fetch_pr_commit_with_token(
    repo_root: &Path,
    pr_number: u64,
    head_sha: &str,
    head_ref: &str,
    gh_token: Option<&SecretString>,
) -> Result<(), WorktreeError> {
    fetch_pr_commit_for_branch_with_token(
        repo_root,
        DEFAULT_BRANCH_NAME,
        pr_number,
        head_sha,
        head_ref,
        gh_token,
    )
}

/// Computes the unified diff, diff stat, and changed file list for `base_branch...head_sha`.
pub fn compute_pr_diff(
    workdir: &Path,
    base_branch: &str,
    head_sha: &str,
) -> Result<PrDiffSnapshot, WorktreeError> {
    diff_against(
        workdir,
        &format!("refs/remotes/origin/{base_branch}"),
        head_sha,
    )
}

pub(crate) fn diff_against(
    workdir: &Path,
    base_ref: &str,
    head_sha: &str,
) -> Result<PrDiffSnapshot, WorktreeError> {
    if !fabrica_core::attempt::is_valid_sha40(head_sha) {
        return Err(WorktreeError::InvariantViolation(
            "PR diff requires a full head SHA".into(),
        ));
    }
    let base = run_git(workdir, &["merge-base", "--all", base_ref, head_sha])?;
    if !fabrica_core::attempt::is_valid_sha40(&base) {
        return Err(WorktreeError::InvariantViolation(
            "PR diff requires a unique merge base".into(),
        ));
    }
    let unified_diff = run_git_raw(workdir, &["diff", "--unified=3", &base, head_sha, "--"])?;
    let diff_stat = run_git(workdir, &["diff", "--stat", &base, head_sha, "--"])?;
    // Keep both rename endpoints, without Git quoting or lossy path conversion.
    let names = run_git_bytes(
        workdir,
        &[
            "diff",
            "--name-only",
            "-z",
            "--no-renames",
            "--ignore-submodules=none",
            &base,
            head_sha,
            "--",
        ],
        None,
    )?;
    let names = String::from_utf8(names).map_err(|_| {
        WorktreeError::InvariantViolation("PR diff contains a non-UTF-8 path".into())
    })?;
    if !names.is_empty() && !names.ends_with('\0') {
        return Err(WorktreeError::InvariantViolation(
            "Incomplete PR changed-path list".into(),
        ));
    }
    let changed_files = names.split_terminator('\0').map(str::to_owned).collect();
    Ok(PrDiffSnapshot {
        unified_diff,
        diff_stat,
        changed_files,
    })
}

/// Returns `true` when `refs/remotes/origin/<default_branch>` is an ancestor of `HEAD` in `workdir`.
pub fn is_origin_branch_ancestor(
    workdir: &Path,
    default_branch: &str,
) -> Result<bool, WorktreeError> {
    is_origin_branch_ancestor_with_token(workdir, default_branch, None)
}

/// Refreshes `origin/<default_branch>` using an optional HTTPS token via ephemeral `GIT_ASKPASS`
/// and returns `true` when `refs/remotes/origin/<default_branch>` is an ancestor of `HEAD` in `workdir`.
pub fn is_origin_branch_ancestor_with_token(
    workdir: &Path,
    default_branch: &str,
    gh_token: Option<&SecretString>,
) -> Result<bool, WorktreeError> {
    let target = refresh_origin_branch_with_token(workdir, default_branch, gh_token)?;
    is_ancestor(workdir, &target, "HEAD")
}

pub(crate) fn is_ancestor(workdir: &Path, target: &str, head: &str) -> Result<bool, WorktreeError> {
    if !fabrica_core::attempt::is_valid_sha40(target) {
        return Err(WorktreeError::InvariantViolation(
            "Sync requires a full target SHA".into(),
        ));
    }
    let args = ["merge-base", "--is-ancestor", target, head];
    let output = scrubbed_git_command(workdir).args(args).output()?;
    match output.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(WorktreeError::GitCommand {
            args: args.into_iter().map(str::to_owned).collect(),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        }),
    }
}

/// Returns `true` when `refs/remotes/origin/main` is an ancestor of `HEAD` in `workdir`.
pub fn is_origin_main_ancestor(workdir: &Path) -> Result<bool, WorktreeError> {
    is_origin_main_ancestor_with_token(workdir, None)
}

/// Refreshes `origin/main` using an optional HTTPS token via ephemeral `GIT_ASKPASS` and returns
/// `true` when `refs/remotes/origin/main` is an ancestor of `HEAD` in `workdir`.
pub fn is_origin_main_ancestor_with_token(
    workdir: &Path,
    gh_token: Option<&SecretString>,
) -> Result<bool, WorktreeError> {
    is_origin_branch_ancestor_with_token(workdir, DEFAULT_BRANCH_NAME, gh_token)
}

/// Refreshes `origin/<default_branch>` and merges it into `HEAD` in `workdir`.
///
/// If merge conflicts occur, leaves the worktree in the conflicted state so Stage 5c
/// (`conflict_resolution`) can inspect and resolve them, returning the unmerged file list.
pub fn merge_origin_branch(
    workdir: &Path,
    default_branch: &str,
) -> Result<MergeOriginMainResult, WorktreeError> {
    merge_origin_branch_with_token(workdir, default_branch, None)
}

/// Refreshes `origin/<default_branch>` using an optional HTTPS token via ephemeral `GIT_ASKPASS`
/// and merges it into `HEAD` in `workdir`.
pub fn merge_origin_branch_with_token(
    workdir: &Path,
    default_branch: &str,
    gh_token: Option<&SecretString>,
) -> Result<MergeOriginMainResult, WorktreeError> {
    let target = refresh_origin_branch_with_token(workdir, default_branch, gh_token)?;
    merge_sync_target(workdir, &target)
}

pub(crate) fn merge_sync_target(
    workdir: &Path,
    target: &str,
) -> Result<MergeOriginMainResult, WorktreeError> {
    if is_ancestor(workdir, target, "HEAD")? {
        return Ok(MergeOriginMainResult::AlreadyUpToDate);
    }

    let output = scrubbed_git_command(workdir)
        .args(["merge", "--no-edit", target])
        .output()?;

    if output.status.success() {
        let new_head_sha = current_head_sha(workdir)?;
        return Ok(MergeOriginMainResult::MergedCleanly { new_head_sha });
    }

    let unmerged = run_git_bytes(
        workdir,
        &["diff", "--name-only", "--diff-filter=U", "-z"],
        None,
    )?;
    let names = String::from_utf8(unmerged)
        .map_err(|_| WorktreeError::InvariantViolation("Non-UTF-8 merge conflict path".into()))?;
    let conflict_files: Vec<_> = names.split_terminator('\0').map(str::to_owned).collect();

    if !conflict_files.is_empty() {
        // Unmerged index entries also include binaries and structural conflicts. Only
        // a combined text hunk gives conflict_resolution both sides to reconcile.
        for path in &conflict_files {
            let diff = run_git_raw(
                workdir,
                &[
                    "--literal-pathspecs",
                    "diff",
                    "--cc",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--no-color",
                    "--",
                    path,
                ],
            )?;
            if !diff.lines().any(|line| line.starts_with("@@@ ")) {
                return Ok(MergeOriginMainResult::NonTextualConflicts);
            }
        }
        return Ok(MergeOriginMainResult::Conflicts { conflict_files });
    }

    Err(WorktreeError::GitCommand {
        args: vec![
            "merge".to_string(),
            "--no-edit".to_string(),
            target.to_owned(),
        ],
        stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
    })
}

/// Refreshes `origin/main` and merges it into `HEAD` in `workdir`.
pub fn merge_origin_main(workdir: &Path) -> Result<MergeOriginMainResult, WorktreeError> {
    merge_origin_main_with_token(workdir, None)
}

/// Refreshes `origin/main` using an optional HTTPS token via ephemeral `GIT_ASKPASS` and merges
/// it into `HEAD` in `workdir`.
pub fn merge_origin_main_with_token(
    workdir: &Path,
    gh_token: Option<&SecretString>,
) -> Result<MergeOriginMainResult, WorktreeError> {
    merge_origin_branch_with_token(workdir, DEFAULT_BRANCH_NAME, gh_token)
}

/// Aborts an in-progress merge in `workdir` (benign no-op if no merge is in progress).
pub fn abort_merge(workdir: &Path) -> Result<(), WorktreeError> {
    let _ = run_git(workdir, &["merge", "--abort"]);
    Ok(())
}

/// Reads a tracked file directly from `origin/<default_branch>` without touching the working tree.
pub fn read_file_from_origin_branch(
    repo_root: &Path,
    default_branch: &str,
    relative_path: &str,
) -> Result<String, WorktreeError> {
    let spec = format!("{}:{relative_path}", origin_branch_ref(default_branch));
    run_git(repo_root, &["show", &spec])
}

/// Reads a tracked file directly from `origin/main` without touching the working tree.
pub fn read_file_from_origin_main(
    repo_root: &Path,
    relative_path: &str,
) -> Result<String, WorktreeError> {
    read_file_from_origin_branch(repo_root, DEFAULT_BRANCH_NAME, relative_path)
}

/// Resolves the Git repository root (`--show-toplevel`) from `dir`.
pub fn resolve_repo_root(dir: &Path) -> Result<PathBuf, WorktreeError> {
    let raw = run_git(dir, &["rev-parse", "--show-toplevel"])?;
    Ok(PathBuf::from(raw))
}

/// Onboarding has no explicit repository override. Require one GitHub.com destination
/// for both fetch and push, including Git's URL rewrites, without surfacing raw URLs.
pub fn resolve_onboarding_origin(dir: &Path) -> Result<String, &'static str> {
    let resolve = |args: &[&str]| {
        let urls = run_git_raw(dir, args).map_err(|_| "missing or unreadable git origin")?;
        let mut lines = urls.lines();
        let url = lines.next().ok_or("missing git origin URL")?;
        if lines.next().is_some() {
            return Err("ambiguous origin: expected a single URL");
        }
        if ![
            "https://github.com/",
            "git@github.com:",
            "ssh://git@github.com/",
        ]
        .iter()
        .any(|prefix| url.starts_with(prefix))
        {
            return Err(
                "origin must be a GitHub.com HTTPS or SSH URL without embedded credentials",
            );
        }
        fabrica_core::pool::parse_owner_repo_from_git_url(url)
            .filter(|repo| !repo.split('/').any(|part| matches!(part, "." | "..")))
            .ok_or("invalid origin: expected a GitHub owner/repository")
    };
    let repo = resolve(&["remote", "get-url", "--all", "origin"])?;
    let push = resolve(&["remote", "get-url", "--push", "--all", "origin"])?;
    if !repo.eq_ignore_ascii_case(&push) {
        return Err("ambiguous origin: fetch and push repositories differ");
    }
    Ok(repo)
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

pub(crate) fn is_working_tree_clean(workdir: &Path) -> Result<bool, WorktreeError> {
    Ok(run_git_raw(
        workdir,
        &["status", "--porcelain", "--untracked-files=normal"],
    )?
    .is_empty())
}

pub(crate) fn remote_branch_sha_with_token(
    repo_root: &Path,
    branch: &str,
    gh_token: Option<&SecretString>,
) -> Result<Option<String>, WorktreeError> {
    let target = format!("refs/heads/{branch}");
    // Without --exit-code a successful empty listing means no match; Git failures stay errors.
    let listing = run_git_with_token_raw(
        repo_root,
        &["ls-remote", "--heads", "--refs", "origin", &target],
        gh_token,
    )?;
    let invalid =
        || WorktreeError::InvariantViolation(format!("invalid ls-remote result for {target}"));
    let mut head = None;
    for line in listing.lines() {
        let (sha, name) = line.split_once('\t').ok_or_else(invalid)?;
        if !fabrica_core::attempt::is_valid_sha40(sha) {
            return Err(invalid());
        }
        // Git also matches patterns at slash boundaries inside longer ref names.
        if name == target {
            if head.is_some() {
                return Err(invalid());
            }
            head = Some(sha.to_string());
        } else if !name.starts_with("refs/heads/") || !name.ends_with(&format!("/{target}")) {
            return Err(invalid());
        }
    }
    Ok(head)
}

/// Pushes `HEAD` to `origin/<branch>` using the agent's `GH_TOKEN` via an ephemeral
/// `GIT_ASKPASS` script (never embedding credentials in CLI arguments or remote URLs per ADR 0003).
pub fn push_branch_with_token(
    workdir: &Path,
    branch: &str,
    gh_token: Option<&SecretString>,
) -> Result<(), WorktreeError> {
    let refspec = format!("HEAD:refs/heads/{branch}");
    run_git_with_token(workdir, &["push", "-u", "origin", &refspec], gh_token).map(|_| ())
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
    local_branch: Option<String>,
    base_sha: String,
    metadata_path: Option<PathBuf>,
    reaped_worktrees: Vec<ReapedWorktree>,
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
            local_branch: None,
            base_sha,
            metadata_path: None,
            reaped_worktrees: Vec::new(),
            worktree_created: true,
            branch_created: false,
            cleaned: false,
        }
    }

    fn armed_branch(
        repo_root: PathBuf,
        path: PathBuf,
        branch: String,
        local_branch: String,
        base_sha: String,
        reaped_worktrees: Vec<ReapedWorktree>,
    ) -> Self {
        Self {
            repo_root,
            path,
            branch: Some(branch),
            local_branch: Some(local_branch),
            base_sha,
            metadata_path: None,
            reaped_worktrees,
            worktree_created: true,
            branch_created: true,
            cleaned: false,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Canonical remote target branch name (e.g. `issue/<n>-<slug>` or `<remote_branch>`).
    pub fn branch(&self) -> Option<&str> {
        self.branch.as_deref()
    }

    /// Ephemeral local Git branch checked out in this worktree (e.g. `<branch>--fabrica-<id>`).
    pub fn local_branch(&self) -> Option<&str> {
        self.local_branch.as_deref()
    }

    /// Exact base commit SHA recorded when the worktree was created (used for Stage 3/5 invariants).
    pub fn base_sha(&self) -> &str {
        &self.base_sha
    }

    /// Stale Fabrica-owned worktrees that were automatically reaped before creating this worktree.
    pub fn reaped_worktrees(&self) -> &[ReapedWorktree] {
        &self.reaped_worktrees
    }

    /// Verifies read-only stage invariants: working tree is clean and `HEAD` matches `expected_sha`.
    pub fn verify_clean_and_at_sha(&self, expected_sha: &str) -> Result<(), WorktreeError> {
        if !is_working_tree_clean(&self.path)? {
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
            && let Some(local_branch) = &self.local_branch
        {
            let _ = run_git(&self.repo_root, &["branch", "-D", local_branch]);
        }

        if let Some(meta_path) = &self.metadata_path {
            let _ = std::fs::remove_file(meta_path);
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
#[derive(Clone)]
pub struct WorktreeManager {
    repo_root: PathBuf,
    base_dir: PathBuf,
    default_branch: String,
    holder: Option<WorktreeHolder>,
    pid_liveness: PidLivenessFn,
    token_provider: Option<GitTokenProvider>,
}

impl std::fmt::Debug for WorktreeManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorktreeManager")
            .field("repo_root", &self.repo_root)
            .field("base_dir", &self.base_dir)
            .field("default_branch", &self.default_branch)
            .field("holder", &self.holder)
            .finish_non_exhaustive()
    }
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
            default_branch: DEFAULT_BRANCH_NAME.to_string(),
            holder: None,
            pid_liveness: Arc::new(is_pid_alive),
            token_provider: None,
        })
    }

    /// Configures the remote default branch name (defaults to `"main"` when unspecified or blank).
    #[must_use]
    pub fn with_default_branch(mut self, default_branch: impl Into<String>) -> Self {
        let raw = default_branch.into();
        self.default_branch = normalize_default_branch(Some(&raw)).to_string();
        self
    }

    /// Returns the configured remote default branch name.
    pub fn default_branch(&self) -> &str {
        &self.default_branch
    }

    /// Attaches a live Git authentication token provider resolved dynamically before each remote
    /// fetch operation (for example, `AgentAppTokenProvider` or `GH_TOKEN`).
    #[must_use]
    pub fn with_token_provider(mut self, provider: GitTokenProvider) -> Self {
        self.token_provider = Some(provider);
        self
    }

    pub(crate) fn token_provider(&self) -> Option<&GitTokenProvider> {
        self.token_provider.as_ref()
    }

    fn resolve_token(&self) -> Result<Option<SecretString>, WorktreeError> {
        match &self.token_provider {
            Some(provider) => provider().map_err(WorktreeError::AuthToken),
            None => Ok(None),
        }
    }

    /// Attaches holder metadata (`agent_login`, `run_id`, `pid`) written into `<git-common-dir>/fabrica-worktrees/`
    /// and the worktree's Git admin directory for peer diagnostics and stale-worktree reaping.
    #[must_use]
    pub fn with_holder(mut self, holder: WorktreeHolder) -> Self {
        self.holder = Some(holder);
        self
    }

    /// Overrides the PID liveness probe (primarily for deterministic testing).
    #[must_use]
    pub fn with_pid_liveness_check<F>(mut self, check: F) -> Self
    where
        F: Fn(u32) -> bool + Send + Sync + 'static,
    {
        self.pid_liveness = Arc::new(check);
        self
    }

    pub fn base_dir(&self) -> &Path {
        &self.base_dir
    }

    /// Prunes dead/orphaned Fabrica-owned worktrees belonging to the current agent identity
    /// (dead PID or missing directory) and runs `git worktree prune`.
    ///
    /// Live worktrees, sibling agents' worktrees, and unmanaged/human worktrees are left untouched.
    pub fn reap_stale_own_worktrees(&self) -> Result<Vec<ReapedWorktree>, WorktreeError> {
        let _clone_lock = acquire_clone_worktree_lock(&self.repo_root)?;
        let mut reaped = Vec::new();
        if let Some(holder) = &self.holder {
            for (meta_path, meta) in self.load_all_owner_metadata() {
                if !agent_logins_match(&meta.agent, &holder.agent_login) {
                    continue;
                }
                if let Some(reason) = self.classify_reap_reason(&meta)
                    && let Ok(Some(entry)) =
                        self.reap_worktree_entry(Some(&meta_path), &meta, reason)
                {
                    reaped.push(entry);
                }
            }
        }
        let _ = run_git(&self.repo_root, &["worktree", "prune"]);
        Ok(reaped)
    }

    /// Creates a detached read-only worktree at `origin/<default_branch>` (Stages 2 & 7).
    pub fn create_detached_at_origin_main(
        &self,
        label: &str,
    ) -> Result<WorktreeGuard, WorktreeError> {
        let token = self.resolve_token()?;
        let origin_main_sha = refresh_origin_branch_with_token(
            &self.repo_root,
            &self.default_branch,
            token.as_ref(),
        )?;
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
        guard.metadata_path = self.write_owner_metadata(&dir, None, None, None)?;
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
        let token = self.resolve_token()?;
        fetch_pr_commit_for_branch_with_token(
            &self.repo_root,
            &self.default_branch,
            pr_number,
            head_sha,
            head_ref,
            token.as_ref(),
        )?;
        self.create_detached_at_commit(head_sha, &format!("review-pr-{pr_number}"))
    }

    /// Creates a dedicated feature worktree from `origin/<default_branch>` targeting canonical
    /// remote branch `issue/<n>-<slug>` on an ephemeral local branch (`<branch>--fabrica-<id>`)
    /// and records the exact `base_sha`.
    ///
    /// Automatically reaps a dead/orphaned Fabrica-owned worktree holding the target canonical
    /// branch (dead PID or missing directory), fails closed with [`WorktreeError::AlreadyExists`]
    /// if a live Fabrica runner holds it, and leaves unmanaged/human worktrees and local branch
    /// refs untouched without blocking setup.
    pub fn create_feature_worktree(
        &self,
        issue_number: u64,
        title_or_slug: &str,
    ) -> Result<WorktreeGuard, WorktreeError> {
        let token = self.resolve_token()?;
        let _clone_lock = acquire_clone_worktree_lock(&self.repo_root)?;
        let base_sha = refresh_origin_branch_with_token(
            &self.repo_root,
            &self.default_branch,
            token.as_ref(),
        )?;
        let branch = issue_branch_name(issue_number, title_or_slug);
        let dir = self.unique_worktree_dir(&format!("issue-{issue_number}"));

        let reaped = self.resolve_or_reap_branch_conflict(&branch)?;
        let local_branch = self.unique_ephemeral_branch(&branch);
        check_path_conflict(&dir)?;

        let dir_str = dir.display().to_string();
        if let Err(err) = run_git(
            &self.repo_root,
            &["worktree", "add", "-b", &local_branch, &dir_str, &base_sha],
        ) {
            return Err(self.classify_worktree_add_error(Some(&local_branch), &dir, err));
        }

        let mut guard = WorktreeGuard::armed_branch(
            self.repo_root.clone(),
            dir.clone(),
            branch.clone(),
            local_branch.clone(),
            base_sha,
            reaped,
        );
        guard.metadata_path = self.write_owner_metadata(
            &dir,
            Some(&branch),
            Some(&local_branch),
            Some(issue_number),
        )?;
        Ok(guard)
    }

    /// Reconstructs a local worktree from a remote PR branch after a restart (Stage 1 / Stage 5)
    /// on an ephemeral local branch (`<remote_branch>--fabrica-<id>`).
    ///
    /// Automatically reaps a dead/orphaned Fabrica-owned worktree holding the target canonical
    /// branch (dead PID or missing directory), fails closed with [`WorktreeError::AlreadyExists`]
    /// if a live Fabrica runner holds it, and leaves unmanaged/human worktrees and local branch
    /// refs untouched without blocking reconstruction.
    pub fn reconstruct_remote_pr_worktree(
        &self,
        remote_branch: &str,
    ) -> Result<WorktreeGuard, WorktreeError> {
        let token = self.resolve_token()?;
        let _clone_lock = acquire_clone_worktree_lock(&self.repo_root)?;
        let _ = refresh_origin_branch_with_token(
            &self.repo_root,
            &self.default_branch,
            token.as_ref(),
        )?;
        let refspec = format!("refs/heads/{remote_branch}:refs/remotes/origin/{remote_branch}");
        run_git_with_token(
            &self.repo_root,
            &["fetch", "origin", &refspec],
            token.as_ref(),
        )?;

        let remote_ref = format!("refs/remotes/origin/{remote_branch}");
        let dir = self.unique_worktree_dir("pr-resume");

        let reaped = self.resolve_or_reap_branch_conflict(remote_branch)?;
        let local_branch = self.unique_ephemeral_branch(remote_branch);
        check_path_conflict(&dir)?;

        let dir_str = dir.display().to_string();
        if let Err(err) = run_git(
            &self.repo_root,
            &[
                "worktree",
                "add",
                "--track",
                "-b",
                &local_branch,
                &dir_str,
                &remote_ref,
            ],
        ) {
            return Err(self.classify_worktree_add_error(Some(&local_branch), &dir, err));
        }

        let mut guard = WorktreeGuard::armed_branch(
            self.repo_root.clone(),
            dir.clone(),
            remote_branch.to_string(),
            local_branch.clone(),
            String::new(),
            reaped,
        );
        let issue_number = parse_issue_number_from_branch(remote_branch);
        guard.metadata_path = self.write_owner_metadata(
            &dir,
            Some(remote_branch),
            Some(&local_branch),
            issue_number,
        )?;
        let default_remote_ref = origin_branch_ref(&self.default_branch);
        guard.base_sha = run_git(&dir, &["merge-base", &default_remote_ref, "HEAD"])
            .or_else(|_| run_git(&dir, &["rev-parse", "HEAD"]))?;
        Ok(guard)
    }

    fn write_owner_metadata(
        &self,
        worktree_path: &Path,
        branch: Option<&str>,
        local_branch: Option<&str>,
        issue_number: Option<u64>,
    ) -> Result<Option<PathBuf>, WorktreeError> {
        let Some(holder) = &self.holder else {
            return Ok(None);
        };
        let git_dir = resolve_worktree_git_dir(worktree_path)?;
        std::fs::write(git_dir.join(HOLDER_METADATA_FILE), holder.format_metadata())?;

        let meta_dir = resolve_owner_metadata_dir(&self.repo_root)?;
        std::fs::create_dir_all(&meta_dir)?;
        let meta = WorktreeOwnerMetadata {
            agent: holder.agent_login.clone(),
            pid: holder.pid,
            run_id: holder.run_id.clone(),
            worktree_path: canonicalize_best_effort(worktree_path),
            branch: branch.map(ToString::to_string),
            local_branch: local_branch.map(ToString::to_string),
            issue_number,
            created_at: Utc::now(),
        };
        let id = Uuid::new_v4().simple().to_string();
        let meta_path = meta_dir.join(format!("{id}.json"));
        let tmp_path = meta_dir.join(format!(".{id}.json.tmp"));
        let serialized = meta.to_json().map_err(|e| {
            WorktreeError::InvariantViolation(format!("failed to serialize owner metadata: {e}"))
        })?;
        std::fs::write(&tmp_path, serialized)?;
        if let Err(err) = std::fs::rename(&tmp_path, &meta_path) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(WorktreeError::Io(err));
        }
        Ok(Some(meta_path))
    }

    fn load_all_owner_metadata(&self) -> Vec<(PathBuf, WorktreeOwnerMetadata)> {
        let Ok(meta_dir) = resolve_owner_metadata_dir(&self.repo_root) else {
            return Vec::new();
        };
        let Ok(entries) = std::fs::read_dir(&meta_dir) else {
            return Vec::new();
        };
        let mut records = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            if let Ok(raw) = std::fs::read_to_string(&path)
                && let Ok(meta) = WorktreeOwnerMetadata::from_json(&raw)
            {
                records.push((path, meta));
            }
        }
        records
    }

    /// Classifies whether an existing Fabrica-owned worktree record is dead or orphaned and
    /// eligible for cattle reaping.
    ///
    /// Relies on two invariants:
    /// 1. Each OS process running `fabrica run` mints exactly one `run_id` per start
    ///    (`handle_run`), so a same-agent record with `meta.pid == holder.pid` and
    ///    `meta.run_id != holder.run_id` proves the previous process that held this PID has
    ///    exited (e.g., container restarts where `fabrica` is PID 1 on every start).
    /// 2. PID-based liveness is only meaningful within a single PID namespace per clone
    ///    (never share mutable `/work` volumes across containers). Restricting the same-PID
    ///    shortcut to matching `agent_login` preserves fail-safe behavior for different-agent
    ///    records if a clone is accidentally shared across PID namespaces.
    fn classify_reap_reason(&self, meta: &WorktreeOwnerMetadata) -> Option<WorktreeReapReason> {
        if let Some(holder) = &self.holder
            && agent_logins_match(&meta.agent, &holder.agent_login)
            && meta.pid == holder.pid
            && meta.run_id != holder.run_id
        {
            return Some(WorktreeReapReason::DeadPid);
        }
        if !(self.pid_liveness)(meta.pid) {
            Some(WorktreeReapReason::DeadPid)
        } else if !meta.worktree_path.exists() {
            Some(WorktreeReapReason::MissingDirectory)
        } else {
            None
        }
    }

    fn reap_worktree_entry(
        &self,
        meta_file: Option<&Path>,
        meta: &WorktreeOwnerMetadata,
        reason: WorktreeReapReason,
    ) -> Result<Option<ReapedWorktree>, WorktreeError> {
        if paths_equivalent(&meta.worktree_path, &self.repo_root) {
            return Err(WorktreeError::InvariantViolation(format!(
                "refusing to reap main repository root '{}'",
                self.repo_root.display()
            )));
        }

        let path_exists = std::fs::symlink_metadata(&meta.worktree_path).is_ok();
        let expected_local_branch = meta.local_branch.as_deref().or(meta.branch.as_deref());
        let checkouts = try_list_worktree_checkouts(&self.repo_root)?;
        let current_checkout = checkouts
            .iter()
            .find(|entry| paths_equivalent(&entry.path, &meta.worktree_path));

        let disposition = if path_exists {
            match current_checkout {
                Some(entry)
                    if !entry.prunable
                        && is_linked_worktree_of_repo(&self.repo_root, &meta.worktree_path)
                        && read_worktree_holder(&meta.worktree_path).is_some_and(|holder| {
                            worktree_holder_matches_record(&holder, meta)
                        }) =>
                {
                    if worktree_checkout_conflicts_with_record(entry, expected_local_branch) {
                        ReapDirectoryDisposition::ConflictingOwnedWorktree
                    } else {
                        ReapDirectoryDisposition::ConfirmedOwnedWorktree
                    }
                }
                _ => ReapDirectoryDisposition::UnconfirmedExistingPath,
            }
        } else {
            ReapDirectoryDisposition::AlreadyMissing
        };

        let mut preserved_unowned_path = false;
        match disposition {
            ReapDirectoryDisposition::AlreadyMissing => {
                let _ = run_git(&self.repo_root, &["worktree", "prune"]);
            }
            ReapDirectoryDisposition::ConfirmedOwnedWorktree => {
                let path_str = meta.worktree_path.display().to_string();
                if run_git(
                    &self.repo_root,
                    &["worktree", "remove", "--force", &path_str],
                )
                .is_err()
                    && meta.worktree_path.exists()
                {
                    std::fs::remove_dir_all(&meta.worktree_path)?;
                }
                let _ = run_git(&self.repo_root, &["worktree", "prune"]);
            }
            ReapDirectoryDisposition::ConflictingOwnedWorktree => {
                preserved_unowned_path = true;
                if let Ok(git_dir) = resolve_worktree_git_dir(&meta.worktree_path) {
                    // Preserve a corroborated worktree whose current checkout conflicts with its
                    // ownership record, removing only its matching stale Fabrica holder metadata
                    // so future fallback scans ignore it.
                    let _ = std::fs::remove_file(git_dir.join(HOLDER_METADATA_FILE));
                }
            }
            ReapDirectoryDisposition::UnconfirmedExistingPath => {
                // Preserve any existing path that is not positively confirmed as a registered
                // linked worktree of this clone owned by the recorded runner identity without
                // modifying its files or Git metadata.
                preserved_unowned_path = true;
            }
        }

        let branch_to_delete = match disposition {
            ReapDirectoryDisposition::UnconfirmedExistingPath => meta.local_branch.as_deref(),
            ReapDirectoryDisposition::AlreadyMissing
            | ReapDirectoryDisposition::ConfirmedOwnedWorktree
            | ReapDirectoryDisposition::ConflictingOwnedWorktree => expected_local_branch,
        };
        if let Some(local_branch) = branch_to_delete
            && find_worktree_for_branch(&self.repo_root, local_branch).is_none()
            && local_branch_exists(&self.repo_root, local_branch)
        {
            let _ = run_git(&self.repo_root, &["branch", "-D", local_branch]);
        }

        if let Some(path) = meta_file {
            let _ = std::fs::remove_file(path);
        }
        // Also remove any duplicate metadata files referencing the same worktree path and
        // runner identity so another runner's metadata for a reused path is never deleted.
        for (other_path, other_meta) in self.load_all_owner_metadata() {
            if paths_equivalent(&other_meta.worktree_path, &meta.worktree_path)
                && worktree_holder_matches_record(&other_meta.to_holder(), meta)
            {
                let _ = std::fs::remove_file(other_path);
            }
        }

        if preserved_unowned_path {
            return Ok(None);
        }

        Ok(Some(ReapedWorktree {
            worktree_path: meta.worktree_path.clone(),
            branch: meta.branch.clone(),
            owner_agent: meta.agent.clone(),
            owner_pid: meta.pid,
            owner_run_id: meta.run_id.clone(),
            issue_number: meta.issue_number,
            reason,
        }))
    }

    fn resolve_or_reap_branch_conflict(
        &self,
        branch: &str,
    ) -> Result<Vec<ReapedWorktree>, WorktreeError> {
        let all_metadata = self.load_all_owner_metadata();
        let checkouts = list_worktree_checkouts(&self.repo_root);
        let mut candidates: Vec<(Option<PathBuf>, WorktreeOwnerMetadata)> = Vec::new();

        // 1. Collect Fabrica JSON owner metadata records matching this canonical branch using
        //    only the recorded ownership fields (never inferring ownership from whatever branch
        //    is currently checked out at that path).
        for (meta_path, meta) in &all_metadata {
            let matches_canonical = meta.branch.as_deref() == Some(branch)
                || meta
                    .local_branch
                    .as_deref()
                    .map(canonical_branch_from_local)
                    == Some(branch);

            if !matches_canonical {
                continue;
            }

            let mut matched_meta = meta.clone();
            if matched_meta.branch.is_none() {
                matched_meta.branch = Some(branch.to_string());
            }
            candidates.push((Some(meta_path.clone()), matched_meta));
        }

        // 2. Fallback to `<git-dir>/fabrica-holder` on active worktrees whose checked-out branch
        //    maps to this canonical branch ONLY when no JSON owner metadata exists for that path.
        //    Unmanaged/human worktrees (no metadata and no holder, or the main repo root) are left
        //    untouched.
        for wt in &checkouts {
            let Some(wt_branch) = wt.branch.as_deref() else {
                continue;
            };
            if paths_equivalent(&wt.path, &self.repo_root) {
                continue;
            }
            if canonical_branch_from_local(wt_branch) != branch {
                continue;
            }
            if all_metadata
                .iter()
                .any(|(_, meta)| paths_equivalent(&meta.worktree_path, &wt.path))
            {
                continue;
            }
            if !wt.prunable
                && is_linked_worktree_of_repo(&self.repo_root, &wt.path)
                && let Some(holder) = read_worktree_holder(&wt.path)
            {
                candidates.push((
                    None,
                    WorktreeOwnerMetadata {
                        agent: holder.agent_login,
                        pid: holder.pid,
                        run_id: holder.run_id,
                        worktree_path: wt.path.clone(),
                        branch: Some(branch.to_string()),
                        local_branch: Some(wt_branch.to_string()),
                        issue_number: parse_issue_number_from_branch(branch),
                        created_at: Utc::now(),
                    },
                ));
            }
        }

        // 3. Fail closed if any live Fabrica runner holds a worktree for this canonical branch.
        let mut reapable: Vec<(Option<PathBuf>, WorktreeOwnerMetadata, WorktreeReapReason)> =
            Vec::new();
        for (meta_file, meta) in candidates {
            if let Some(reason) = self.classify_reap_reason(&meta) {
                reapable.push((meta_file, meta, reason));
            } else {
                let holder = meta.to_holder();
                let detail = format!(
                    "pre-existing branch '{branch}' is already checked out at worktree '{}' (owner: {}); left untouched",
                    meta.worktree_path.display(),
                    holder.display_summary()
                );
                return Err(WorktreeError::AlreadyExists(Box::new(WorktreeConflict {
                    branch: Some(branch.to_string()),
                    existing_worktree_path: Some(meta.worktree_path),
                    owner: Some(holder),
                    detail,
                })));
            }
        }

        // 4. Reap all dead/orphaned Fabrica-owned entries for this canonical branch.
        let mut reaped = Vec::new();
        let mut reaped_paths: Vec<PathBuf> = Vec::new();
        for (meta_file, meta, reason) in reapable {
            if reaped_paths
                .iter()
                .any(|p| paths_equivalent(p, &meta.worktree_path))
            {
                if let Some(path) = meta_file {
                    let _ = std::fs::remove_file(path);
                }
                continue;
            }
            let entry = self.reap_worktree_entry(meta_file.as_deref(), &meta, reason)?;
            reaped_paths.push(meta.worktree_path);
            if let Some(entry) = entry {
                reaped.push(entry);
            }
        }

        Ok(reaped)
    }

    fn check_branch_conflict(&self, branch: &str) -> Result<(), WorktreeError> {
        if let Some(existing_path) = find_worktree_for_branch(&self.repo_root, branch) {
            let owner = self
                .load_all_owner_metadata()
                .into_iter()
                .find(|(_, meta)| paths_equivalent(&meta.worktree_path, &existing_path))
                .map(|(_, meta)| meta.to_holder())
                .or_else(|| read_worktree_holder(&existing_path));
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

    fn unique_ephemeral_branch(&self, canonical_branch: &str) -> String {
        for _ in 0..8 {
            let candidate = ephemeral_local_branch_name(canonical_branch);
            if !local_branch_exists(&self.repo_root, &candidate) {
                return candidate;
            }
        }
        ephemeral_local_branch_name(canonical_branch)
    }
}

fn ephemeral_local_branch_name(canonical_branch: &str) -> String {
    let short_id = &Uuid::new_v4().simple().to_string()[..8];
    format!("{canonical_branch}{EPHEMERAL_BRANCH_MARKER}{short_id}")
}

fn canonical_branch_from_local(local_branch: &str) -> &str {
    if let Some((prefix, suffix)) = local_branch.rsplit_once(EPHEMERAL_BRANCH_MARKER)
        && !prefix.is_empty()
        && suffix.len() == 8
        && suffix.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return prefix;
    }
    local_branch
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

fn resolve_git_common_dir(repo_root: &Path) -> Result<PathBuf, WorktreeError> {
    let raw = run_git(repo_root, &["rev-parse", "--git-common-dir"])?;
    let path = PathBuf::from(raw);
    if path.is_absolute() {
        Ok(path)
    } else {
        Ok(repo_root.join(path))
    }
}

fn resolve_owner_metadata_dir(repo_root: &Path) -> Result<PathBuf, WorktreeError> {
    Ok(resolve_git_common_dir(repo_root)?.join(OWNER_METADATA_DIR))
}

struct CloneWorktreeLockGuard {
    file: std::fs::File,
}

impl Drop for CloneWorktreeLockGuard {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// Acquires an exclusive OS advisory lock (`<git-common-dir>/fabrica-worktrees.lock`)
/// serializing canonical-branch conflict resolution, worktree creation, owner-metadata
/// publication, and stale-worktree reaping across sibling runners sharing a local clone.
///
/// The lock file is intentionally left on disk on drop to avoid the Unix `flock(2)` unlink race.
fn acquire_clone_worktree_lock(repo_root: &Path) -> Result<CloneWorktreeLockGuard, WorktreeError> {
    let lock_path = resolve_git_common_dir(repo_root)?.join(CLONE_SETUP_LOCK_FILE);
    if let Some(parent) = lock_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)?;
    loop {
        match file.lock() {
            Ok(()) => break,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(err) => return Err(WorktreeError::Io(err)),
        }
    }
    Ok(CloneWorktreeLockGuard { file })
}

pub(crate) fn paths_equivalent(a: &Path, b: &Path) -> bool {
    canonicalize_best_effort(a) == canonicalize_best_effort(b)
}

fn read_worktree_holder(worktree_path: &Path) -> Option<WorktreeHolder> {
    let git_dir = resolve_worktree_git_dir(worktree_path).ok()?;
    let raw = std::fs::read_to_string(git_dir.join(HOLDER_METADATA_FILE)).ok()?;
    WorktreeHolder::parse_metadata(&raw)
}

fn worktree_holder_matches_record(holder: &WorktreeHolder, meta: &WorktreeOwnerMetadata) -> bool {
    agent_logins_match(&holder.agent_login, &meta.agent)
        && holder.pid == meta.pid
        && holder.run_id.trim() == meta.run_id.trim()
}

fn local_branch_exists(repo_root: &Path, branch: &str) -> bool {
    let ref_name = format!("refs/heads/{branch}");
    scrubbed_git_command(repo_root)
        .args(["show-ref", "--verify", "--quiet", &ref_name])
        .status()
        .is_ok_and(|s| s.success())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReapDirectoryDisposition {
    AlreadyMissing,
    ConfirmedOwnedWorktree,
    ConflictingOwnedWorktree,
    UnconfirmedExistingPath,
}

/// Returns `true` only when `worktree_path` is a real linked worktree belonging to `repo_root`
/// (its `.git` entry is a regular file pointing into `repo_root`'s `<git-common-dir>/worktrees/`
/// admin directory, its `--show-toplevel` matches `worktree_path`, and its `--git-common-dir`
/// matches `repo_root`).
fn is_linked_worktree_of_repo(repo_root: &Path, worktree_path: &Path) -> bool {
    if !std::fs::symlink_metadata(worktree_path).is_ok_and(|meta| meta.is_dir()) {
        return false;
    }
    let dot_git = worktree_path.join(".git");
    if !std::fs::symlink_metadata(&dot_git).is_ok_and(|meta| meta.is_file()) {
        return false;
    }

    let Ok(repo_common_dir) = resolve_git_common_dir(repo_root) else {
        return false;
    };
    let Ok(wt_toplevel) = run_git(worktree_path, &["rev-parse", "--show-toplevel"]) else {
        return false;
    };
    if !paths_equivalent(Path::new(&wt_toplevel), worktree_path) {
        return false;
    }
    let Ok(wt_common_dir) = resolve_git_common_dir(worktree_path) else {
        return false;
    };
    if !paths_equivalent(&wt_common_dir, &repo_common_dir) {
        return false;
    }
    let Ok(wt_git_dir) = resolve_worktree_git_dir(worktree_path) else {
        return false;
    };
    let canon_git_dir = canonicalize_best_effort(&wt_git_dir);
    let canon_worktrees_root = canonicalize_best_effort(&repo_common_dir.join("worktrees"));
    !paths_equivalent(&wt_git_dir, &repo_common_dir)
        && canon_git_dir != canon_worktrees_root
        && canon_git_dir.starts_with(&canon_worktrees_root)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct WorktreeCheckoutEntry {
    path: PathBuf,
    branch: Option<String>,
    detached: bool,
    prunable: bool,
}

fn try_list_worktree_checkouts(
    repo_root: &Path,
) -> Result<Vec<WorktreeCheckoutEntry>, WorktreeError> {
    let porcelain = run_git_raw(repo_root, &["worktree", "list", "--porcelain"])?;
    let mut entries = Vec::new();
    let mut current: Option<WorktreeCheckoutEntry> = None;

    for line in porcelain.lines() {
        let trimmed = line.trim();
        if let Some(path_str) = line.strip_prefix("worktree ") {
            if let Some(prev) = current.take() {
                entries.push(prev);
            }
            current = Some(WorktreeCheckoutEntry {
                path: PathBuf::from(path_str.trim()),
                branch: None,
                detached: false,
                prunable: false,
            });
        } else if let Some(branch_ref) = line.strip_prefix("branch ") {
            if let Some(short_branch) = branch_ref.trim().strip_prefix("refs/heads/")
                && let Some(entry) = current.as_mut()
            {
                entry.branch = Some(short_branch.to_string());
            }
        } else if trimmed == "detached" {
            if let Some(entry) = current.as_mut() {
                entry.detached = true;
            }
        } else if trimmed == "prunable" || trimmed.starts_with("prunable ") {
            if let Some(entry) = current.as_mut() {
                entry.prunable = true;
            }
        } else if trimmed.is_empty()
            && let Some(prev) = current.take()
        {
            entries.push(prev);
        }
    }
    if let Some(prev) = current.take() {
        entries.push(prev);
    }

    Ok(entries)
}

fn list_worktree_checkouts(repo_root: &Path) -> Vec<WorktreeCheckoutEntry> {
    try_list_worktree_checkouts(repo_root).unwrap_or_default()
}

fn worktree_checkout_conflicts_with_record(
    entry: &WorktreeCheckoutEntry,
    expected_local_branch: Option<&str>,
) -> bool {
    match expected_local_branch {
        Some(expected) => entry.branch.as_deref() != Some(expected),
        None => !entry.detached || entry.branch.is_some(),
    }
}

fn find_worktree_for_branch(repo_root: &Path, branch: &str) -> Option<PathBuf> {
    list_worktree_checkouts(repo_root)
        .into_iter()
        .find_map(|entry| (entry.branch.as_deref() == Some(branch)).then_some(entry.path))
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
            let local_branch_name = guard.local_branch().unwrap().to_string();
            assert!(
                local_branch_name.starts_with("issue/8-bootstrap-runner--fabrica-"),
                "expected ephemeral local branch suffix, got {local_branch_name}"
            );
            assert_ne!(local_branch_name, "issue/8-bootstrap-runner");
            assert_eq!(
                git(guard.path(), &["rev-parse", "--abbrev-ref", "HEAD"]),
                local_branch_name
            );
            std::fs::write(guard.path().join("hello.txt"), "hi\n").unwrap();
            git(guard.path(), &["add", "hello.txt"]);
            git(guard.path(), &["commit", "-m", "feat: add hello"]);
            push_branch_with_token(guard.path(), "issue/8-bootstrap-runner", None).unwrap();
            let pr_sha = git(guard.path(), &["rev-parse", "HEAD"]);
            let branch_name = guard.branch().unwrap().to_string();
            let wt_path = guard.path().to_path_buf();
            guard.cleanup().unwrap();
            assert!(!wt_path.exists());
            let branches = git(&clone, &["branch", "--list", &local_branch_name]);
            assert!(
                branches.is_empty(),
                "ephemeral local branch must be deleted on cleanup"
            );

            // 4. Stage 4 detached worktree at exact PR headRefOid
            let review_guard = mgr.create_detached_at_commit(&pr_sha, "stage4").unwrap();
            assert_eq!(review_guard.base_sha(), pr_sha);
            assert_eq!(review_guard.local_branch(), None);
            review_guard.verify_clean_and_at_sha(&pr_sha).unwrap();
            review_guard.cleanup().unwrap();

            branch_name
        };

        // 5. Reconstruct remote PR branch worktree after simulated restart
        let resumed = mgr.reconstruct_remote_pr_worktree(&pr_branch).unwrap();
        assert_eq!(resumed.branch(), Some(pr_branch.as_str()));
        let resumed_local_branch = resumed.local_branch().unwrap().to_string();
        assert!(resumed_local_branch.starts_with(&format!("{pr_branch}--fabrica-")));
        assert_eq!(resumed.base_sha(), main_sha);
        assert!(resumed.path().join("hello.txt").exists());
        let resumed_path = resumed.path().to_path_buf();
        resumed.cleanup().unwrap();
        assert!(!resumed_path.exists());
        assert_eq!(
            git(&clone, &["branch", "--list", &resumed_local_branch]),
            ""
        );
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
    fn pr_diff_preserves_both_rename_paths_beyond_prompt_limit() {
        let (_tmp, _origin, clone) = init_origin_and_clone();
        let reserved = ".fabrica/old\tpolicy.yml";
        git(&clone, &["mv", ".fabrica/config.yml", reserved]);
        git(&clone, &["commit", "-m", "test: seed reserved path"]);
        git(&clone, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        git(&clone, &["mv", reserved, "z-policy.yml"]);
        std::fs::write(clone.join("a.txt"), "a".repeat(65_537)).unwrap();
        git(&clone, &["add", "."]);
        git(&clone, &["commit", "-m", "test: move policy"]);
        let head = current_head_sha(&clone).unwrap();
        let diff = compute_pr_diff(&clone, "main", &head).unwrap();
        assert!(diff.unified_diff.find("z-policy.yml").unwrap() > 65_536);
        assert_eq!(diff.changed_files, [reserved, "a.txt", "z-policy.yml"]);
        let gate = fabrica_core::completion::evaluate_human_merge_gate(
            &diff.changed_files,
            &[".fabrica/**".into()],
            &[],
            &[],
        );
        assert_eq!(gate.matched_paths, [reserved]);
        assert!(compute_pr_diff(&clone, "missing", &head).is_err());
        assert!(compute_pr_diff(&clone, "main", &head[..12]).is_err());
    }

    #[test]
    fn stage5c_binary_conflict_is_not_a_text_resolution_request() {
        let (_tmp, _, repo) = init_origin_and_clone();
        let write = |data: &[u8]| {
            std::fs::write(repo.join("asset"), data).unwrap();
            git(&repo, &["add", "asset"]);
            git(&repo, &["commit", "-m", "chore: change asset"]);
            current_head_sha(&repo).unwrap()
        };
        let base = write(b"base\0");
        let target = write(b"target\0");
        git(&repo, &["switch", "--detach", &base]);
        write(b"head\0");
        assert_eq!(
            merge_sync_target(&repo, &target).unwrap(),
            MergeOriginMainResult::NonTextualConflicts
        );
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
        push_branch_with_token(feat.path(), &feat_branch, None).unwrap();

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
            pid: std::process::id(),
        };
        let alpha_holder = WorktreeHolder {
            agent_login: "agent-alpha[bot]".to_string(),
            run_id: "run-alpha-1".to_string(),
            pid: std::process::id(),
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
        let beta_local_branch = beta_wt.local_branch().unwrap().to_string();

        // Owner metadata lives outside the tracked working tree, so the worktree stays clean.
        beta_wt.verify_clean_and_at_sha(beta_wt.base_sha()).unwrap();
        let meta_dir = resolve_owner_metadata_dir(&clone).unwrap();
        assert_eq!(
            std::fs::read_dir(&meta_dir).unwrap().count(),
            1,
            "owner metadata file must be recorded under <git-common-dir>/fabrica-worktrees/"
        );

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
            !git(&clone, &["branch", "--list", &beta_local_branch]).is_empty(),
            "peer local branch must survive"
        );

        // Beta can still commit and clean up its own worktree normally, removing metadata.
        git(&beta_path, &["add", "wip.rs"]);
        git(&beta_path, &["commit", "-m", "feat: beta wip"]);
        beta_wt.cleanup().unwrap();
        assert!(!beta_path.exists());
        assert_eq!(
            std::fs::read_dir(&meta_dir).unwrap().count(),
            0,
            "normal cleanup must remove owner metadata file"
        );
    }

    #[cfg(unix)]
    #[test]
    fn os_pid_liveness_detects_self_alive_zero_dead_and_exited_child_dead() {
        assert!(is_pid_alive(std::process::id()));
        assert!(!is_pid_alive(0));

        let mut child = Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .spawn()
            .expect("spawn short-lived child");
        let child_pid = child.id();
        let _ = child.wait().expect("reap child");
        assert!(!is_pid_alive(child_pid));
    }

    #[test]
    fn startup_reaps_only_dead_own_worktrees_and_preserves_live_and_sibling_worktrees() {
        let (_tmp, _origin, clone) = init_origin_and_clone();
        let wt_root = tempdir().unwrap();

        let live_pid = 10_001u32;
        let dead_own_pid = 20_002u32;
        let dead_sibling_pid = 30_003u32;

        // 1. Crashed previous run of agent-alpha leaves behind an orphaned worktree.
        let crashed_alpha_mgr = WorktreeManager::new(
            &clone,
            fabrica_core::worktree::agent_worktree_base_dir(wt_root.path(), "agent-alpha[bot]"),
            &[],
        )
        .unwrap()
        .with_holder(WorktreeHolder {
            agent_login: "agent-alpha[bot]".to_string(),
            run_id: "alpha-crashed".to_string(),
            pid: dead_own_pid,
        });
        let dead_alpha_wt = crashed_alpha_mgr
            .create_feature_worktree(90, "Crashed alpha work")
            .unwrap();
        let dead_alpha_path = dead_alpha_wt.path().to_path_buf();
        let dead_alpha_branch = dead_alpha_wt.branch().unwrap().to_string();
        let dead_alpha_local_branch = dead_alpha_wt.local_branch().unwrap().to_string();
        std::mem::forget(dead_alpha_wt); // Simulate SIGKILL (Drop never runs).

        // 2. Another crashed sibling agent (agent-beta) also has a dead worktree.
        let crashed_beta_mgr = WorktreeManager::new(
            &clone,
            fabrica_core::worktree::agent_worktree_base_dir(wt_root.path(), "agent-beta[bot]"),
            &[],
        )
        .unwrap()
        .with_holder(WorktreeHolder {
            agent_login: "agent-beta[bot]".to_string(),
            run_id: "beta-crashed".to_string(),
            pid: dead_sibling_pid,
        });
        let dead_beta_wt = crashed_beta_mgr
            .create_feature_worktree(91, "Crashed beta work")
            .unwrap();
        let dead_beta_path = dead_beta_wt.path().to_path_buf();
        let dead_beta_local_branch = dead_beta_wt.local_branch().unwrap().to_string();
        std::mem::forget(dead_beta_wt);

        // 3. A live worktree for agent-alpha also exists (must be preserved).
        let live_alpha_mgr = WorktreeManager::new(
            &clone,
            fabrica_core::worktree::agent_worktree_base_dir(wt_root.path(), "agent-alpha[bot]"),
            &[],
        )
        .unwrap()
        .with_holder(WorktreeHolder {
            agent_login: "agent-alpha[bot]".to_string(),
            run_id: "alpha-live".to_string(),
            pid: live_pid,
        })
        .with_pid_liveness_check(move |pid| pid == live_pid);
        let live_alpha_wt = live_alpha_mgr
            .create_feature_worktree(92, "Live alpha work")
            .unwrap();
        let live_alpha_path = live_alpha_wt.path().to_path_buf();

        // Startup reaping for agent-alpha reaps ONLY dead_alpha_wt.
        let reaped = live_alpha_mgr.reap_stale_own_worktrees().unwrap();
        assert_eq!(reaped.len(), 1);
        assert_eq!(reaped[0].worktree_path, dead_alpha_path);
        assert_eq!(
            reaped[0].branch.as_deref(),
            Some(dead_alpha_branch.as_str())
        );
        assert_eq!(reaped[0].owner_agent, "agent-alpha[bot]");
        assert_eq!(reaped[0].owner_pid, dead_own_pid);
        assert_eq!(reaped[0].issue_number, Some(90));
        assert_eq!(reaped[0].reason, WorktreeReapReason::DeadPid);

        assert!(!dead_alpha_path.exists());
        assert_eq!(
            git(&clone, &["branch", "--list", &dead_alpha_local_branch]),
            ""
        );
        assert!(live_alpha_path.exists(), "live own worktree must survive");
        assert!(
            dead_beta_path.exists(),
            "sibling worktree must not be reaped by another agent's startup pass"
        );
        assert_ne!(
            git(&clone, &["branch", "--list", &dead_beta_local_branch]),
            ""
        );

        // Cleanup live_alpha_wt and let beta's startup pass reap dead_beta_wt.
        live_alpha_wt.cleanup().unwrap();
        let restarted_beta = crashed_beta_mgr.with_pid_liveness_check(move |pid| pid == live_pid);
        let beta_reaped = restarted_beta.reap_stale_own_worktrees().unwrap();
        assert_eq!(beta_reaped.len(), 1);
        assert!(!dead_beta_path.exists());
        assert_eq!(
            git(&clone, &["branch", "--list", &dead_beta_local_branch]),
            ""
        );
    }

    #[test]
    fn create_feature_worktree_reaps_dead_same_agent_and_dead_sibling_worktrees() {
        let (_tmp, _origin, clone) = init_origin_and_clone();
        let wt_root = tempdir().unwrap();

        let live_pid = 55_000u32;
        let dead_pid = 55_999u32;

        // 1. Same-agent crash leaves orphaned worktree for issue #90.
        let alpha_crashed = WorktreeManager::new(
            &clone,
            fabrica_core::worktree::agent_worktree_base_dir(wt_root.path(), "agent-alpha[bot]"),
            &[],
        )
        .unwrap()
        .with_holder(WorktreeHolder {
            agent_login: "agent-alpha[bot]".to_string(),
            run_id: "alpha-crash-1".to_string(),
            pid: dead_pid,
        });
        let orphaned = alpha_crashed
            .create_feature_worktree(90, "Reap stale worktrees")
            .unwrap();
        let orphaned_path = orphaned.path().to_path_buf();
        let branch = orphaned.branch().unwrap().to_string();
        std::fs::write(orphaned_path.join("unpushed.txt"), "discard me\n").unwrap();
        std::mem::forget(orphaned);

        // 2. Restarted alpha retries issue #90: reaps dead worktree and succeeds cleanly.
        let alpha_restarted = WorktreeManager::new(
            &clone,
            fabrica_core::worktree::agent_worktree_base_dir(wt_root.path(), "agent-alpha[bot]"),
            &[],
        )
        .unwrap()
        .with_holder(WorktreeHolder {
            agent_login: "agent-alpha[bot]".to_string(),
            run_id: "alpha-retry-2".to_string(),
            pid: live_pid,
        })
        .with_pid_liveness_check(move |pid| pid == live_pid);

        let retry_wt = alpha_restarted
            .create_feature_worktree(90, "Reap stale worktrees")
            .unwrap();
        assert!(!orphaned_path.exists());
        assert_eq!(retry_wt.branch(), Some(branch.as_str()));
        assert_eq!(retry_wt.reaped_worktrees().len(), 1);
        assert_eq!(
            retry_wt.reaped_worktrees()[0].owner_agent,
            "agent-alpha[bot]"
        );
        assert_eq!(
            retry_wt.reaped_worktrees()[0].reason,
            WorktreeReapReason::DeadPid
        );
        assert!(!retry_wt.path().join("unpushed.txt").exists());
        retry_wt.cleanup().unwrap();

        // 3. Sibling agent (beta) crashes holding issue #95; alpha reaps beta's dead worktree.
        let beta_crashed = WorktreeManager::new(
            &clone,
            fabrica_core::worktree::agent_worktree_base_dir(wt_root.path(), "agent-beta[bot]"),
            &[],
        )
        .unwrap()
        .with_holder(WorktreeHolder {
            agent_login: "agent-beta[bot]".to_string(),
            run_id: "beta-crash-1".to_string(),
            pid: dead_pid,
        });
        let beta_orphan = beta_crashed
            .create_feature_worktree(95, "Sibling crash recovery")
            .unwrap();
        let beta_orphan_path = beta_orphan.path().to_path_buf();
        std::mem::forget(beta_orphan);

        let alpha_takeover = alpha_restarted
            .create_feature_worktree(95, "Sibling crash recovery")
            .unwrap();
        assert!(!beta_orphan_path.exists());
        assert_eq!(alpha_takeover.reaped_worktrees().len(), 1);
        assert_eq!(
            alpha_takeover.reaped_worktrees()[0].owner_agent,
            "agent-beta[bot]"
        );
        alpha_takeover.cleanup().unwrap();
    }

    #[test]
    fn reconstruct_remote_pr_worktree_reaps_dead_fabrica_worktree_and_missing_dir_orphan() {
        let (_tmp, _origin, clone) = init_origin_and_clone();
        let wt_root = tempdir().unwrap();

        let live_pid = 66_000u32;
        let dead_pid = 66_999u32;

        // Seed a remote PR branch on origin.
        let seed_mgr = WorktreeManager::new(
            &clone,
            fabrica_core::worktree::agent_worktree_base_dir(wt_root.path(), "agent-alpha[bot]"),
            &[],
        )
        .unwrap()
        .with_holder(WorktreeHolder {
            agent_login: "agent-alpha[bot]".to_string(),
            run_id: "seed-run".to_string(),
            pid: dead_pid,
        });
        let seed_wt = seed_mgr
            .create_feature_worktree(96, "Reconstruct after crash")
            .unwrap();
        let pr_branch = seed_wt.branch().unwrap().to_string();
        let seed_local_branch = seed_wt.local_branch().unwrap().to_string();
        std::fs::write(seed_wt.path().join("pr.txt"), "pushed\n").unwrap();
        git(seed_wt.path(), &["add", "pr.txt"]);
        git(seed_wt.path(), &["commit", "-m", "feat: pushed commit"]);
        push_branch_with_token(seed_wt.path(), &pr_branch, None).unwrap();
        let seed_path = seed_wt.path().to_path_buf();
        // Simulate SIGKILL leaving seed_wt + branch + metadata behind.
        std::mem::forget(seed_wt);

        // Reconstruct reaps dead worktree and checks out origin/<pr_branch> cleanly.
        let resumed_mgr = WorktreeManager::new(
            &clone,
            fabrica_core::worktree::agent_worktree_base_dir(wt_root.path(), "agent-alpha[bot]"),
            &[],
        )
        .unwrap()
        .with_holder(WorktreeHolder {
            agent_login: "agent-alpha[bot]".to_string(),
            run_id: "resume-run".to_string(),
            pid: live_pid,
        })
        .with_pid_liveness_check(move |pid| pid == live_pid);

        let resumed_wt = resumed_mgr
            .reconstruct_remote_pr_worktree(&pr_branch)
            .unwrap();
        assert!(!seed_path.exists());
        assert_eq!(git(&clone, &["branch", "--list", &seed_local_branch]), "");
        assert_eq!(resumed_wt.branch(), Some(pr_branch.as_str()));
        assert_eq!(resumed_wt.reaped_worktrees().len(), 1);
        assert_eq!(
            resumed_wt.reaped_worktrees()[0].reason,
            WorktreeReapReason::DeadPid
        );
        assert!(resumed_wt.path().join("pr.txt").exists());

        // Now simulate missing-directory orphan (even if PID is live, directory vanished!).
        let vanished_path = resumed_wt.path().to_path_buf();
        let vanished_local_branch = resumed_wt.local_branch().unwrap().to_string();
        std::mem::forget(resumed_wt);
        std::fs::remove_dir_all(&vanished_path).unwrap();
        git(&clone, &["worktree", "prune"]);

        let resumed_again = resumed_mgr
            .reconstruct_remote_pr_worktree(&pr_branch)
            .unwrap();
        assert_eq!(
            git(&clone, &["branch", "--list", &vanished_local_branch]),
            ""
        );
        assert_eq!(resumed_again.reaped_worktrees().len(), 1);
        assert_eq!(
            resumed_again.reaped_worktrees()[0].reason,
            WorktreeReapReason::MissingDirectory
        );
        resumed_again.cleanup().unwrap();
    }

    #[test]
    fn unmanaged_human_worktree_is_never_reaped() {
        let (_tmp, _origin, clone) = init_origin_and_clone();
        let wt_root = tempdir().unwrap();

        // Human manually creates a worktree without any Fabrica metadata.
        let branch = issue_branch_name(97, "Human worktree");
        let human_wt = wt_root.path().join("human-wt");
        git(
            &clone,
            &[
                "worktree",
                "add",
                "-b",
                &branch,
                &human_wt.display().to_string(),
                "origin/main",
            ],
        );
        std::fs::write(human_wt.join("notes.txt"), "human wip\n").unwrap();
        let human_head = git(&human_wt, &["rev-parse", "HEAD"]);

        let agent_mgr = WorktreeManager::new(
            &clone,
            fabrica_core::worktree::agent_worktree_base_dir(wt_root.path(), "agent-alpha[bot]"),
            &[],
        )
        .unwrap()
        .with_holder(WorktreeHolder {
            agent_login: "agent-alpha[bot]".to_string(),
            run_id: "alpha-run".to_string(),
            pid: std::process::id(),
        })
        // Even if PID liveness returned false for everything, unmanaged worktrees have no metadata.
        .with_pid_liveness_check(|_| false);

        // Agent succeeds on an ephemeral local branch without colliding with or touching human_wt.
        let agent_wt = agent_mgr
            .create_feature_worktree(97, "Human worktree")
            .unwrap();
        assert_eq!(agent_wt.branch(), Some(branch.as_str()));
        let agent_local_branch = agent_wt.local_branch().unwrap().to_string();
        assert!(agent_local_branch.starts_with(&format!("{branch}--fabrica-")));
        assert_ne!(agent_local_branch, branch);
        assert_eq!(agent_wt.reaped_worktrees(), []);

        // Cleanup removes only the agent's ephemeral local branch, leaving human worktree untouched.
        agent_wt.cleanup().unwrap();
        assert_eq!(git(&clone, &["branch", "--list", &agent_local_branch]), "");
        assert!(human_wt.exists());
        assert_eq!(
            std::fs::read_to_string(human_wt.join("notes.txt")).unwrap(),
            "human wip\n"
        );
        assert_eq!(git(&human_wt, &["rev-parse", "HEAD"]), human_head);
        assert_eq!(
            git(&clone, &["rev-parse", &format!("refs/heads/{branch}")]),
            human_head
        );
        git(
            &clone,
            &[
                "worktree",
                "remove",
                "--force",
                &human_wt.display().to_string(),
            ],
        );
        git(&clone, &["branch", "-D", &branch]);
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

        // 1. create_feature_worktree succeeds on an ephemeral local branch and leaves human ref untouched.
        let setup_local_branch = {
            let setup_wt = mgr.create_feature_worktree(74, "human local work").unwrap();
            assert_eq!(setup_wt.branch(), Some(branch.as_str()));
            let local = setup_wt.local_branch().unwrap().to_string();
            assert!(local.starts_with(&format!("{branch}--fabrica-")));
            assert_ne!(local, branch);
            local
        }; // RAII Drop cleanup
        assert_eq!(git(&clone, &["branch", "--list", &setup_local_branch]), "");
        assert_eq!(
            git(&clone, &["rev-parse", &format!("refs/heads/{branch}")]),
            human_sha,
            "human local branch must remain untouched after create_feature_worktree cleanup"
        );

        // 2. reconstruct_remote_pr_worktree also succeeds and leaves human local branch untouched.
        let recon_wt = mgr.reconstruct_remote_pr_worktree(&branch).unwrap();
        assert_eq!(recon_wt.branch(), Some(branch.as_str()));
        let recon_local_branch = recon_wt.local_branch().unwrap().to_string();
        assert!(recon_local_branch.starts_with(&format!("{branch}--fabrica-")));
        assert!(recon_wt.path().join("human.txt").exists());
        recon_wt.cleanup().unwrap();
        assert_eq!(git(&clone, &["branch", "--list", &recon_local_branch]), "");
        assert_eq!(
            git(&clone, &["rev-parse", &format!("refs/heads/{branch}")]),
            human_sha,
            "human local branch must remain untouched after reconstruct_remote_pr_worktree cleanup"
        );
    }

    #[test]
    fn same_pid_different_run_id_reaps_on_startup_and_preserves_current_run() {
        let (_tmp, _origin, clone) = init_origin_and_clone();
        let wt_root = tempdir().unwrap();
        let shared_pid = std::process::id();

        let crashed_mgr = WorktreeManager::new(
            &clone,
            fabrica_core::worktree::agent_worktree_base_dir(wt_root.path(), "agent-alpha[bot]"),
            &[],
        )
        .unwrap()
        .with_holder(WorktreeHolder {
            agent_login: "agent-alpha[bot]".to_string(),
            run_id: "run-a".to_string(),
            pid: shared_pid,
        });

        let crashed_feature = crashed_mgr
            .create_feature_worktree(97, "Container restart feature")
            .unwrap();
        let crashed_feature_path = crashed_feature.path().to_path_buf();
        let crashed_feature_local_branch = crashed_feature.local_branch().unwrap().to_string();
        std::mem::forget(crashed_feature);

        let crashed_detached = crashed_mgr
            .create_detached_at_origin_main("stage2")
            .unwrap();
        let crashed_detached_path = crashed_detached.path().to_path_buf();
        std::mem::forget(crashed_detached);

        let restarted_mgr = WorktreeManager::new(
            &clone,
            fabrica_core::worktree::agent_worktree_base_dir(wt_root.path(), "agent-alpha[bot]"),
            &[],
        )
        .unwrap()
        .with_holder(WorktreeHolder {
            agent_login: "agent-alpha[bot]".to_string(),
            run_id: "run-b".to_string(),
            pid: shared_pid,
        });

        let live_current = restarted_mgr
            .create_feature_worktree(98, "Live current run")
            .unwrap();
        let live_current_path = live_current.path().to_path_buf();

        // Startup reap uses the default PID liveness probe and must reap both Run A orphans
        // while preserving Run B's own live worktree.
        let reaped = restarted_mgr.reap_stale_own_worktrees().unwrap();
        assert_eq!(reaped.len(), 2);
        assert!(
            reaped
                .iter()
                .all(|entry| entry.reason == WorktreeReapReason::DeadPid
                    && entry.owner_pid == shared_pid
                    && entry.owner_run_id == "run-a")
        );
        assert!(
            reaped
                .iter()
                .any(|entry| entry.worktree_path == crashed_feature_path)
        );
        assert!(
            reaped
                .iter()
                .any(|entry| entry.worktree_path == crashed_detached_path)
        );
        assert!(!crashed_feature_path.exists());
        assert!(!crashed_detached_path.exists());
        assert_eq!(
            git(&clone, &["branch", "--list", &crashed_feature_local_branch]),
            ""
        );
        assert!(
            live_current_path.exists(),
            "same-PID, same-run_id worktree must survive startup reaping"
        );

        // Same PID and same run_id must also never be reaped on conflict.
        let err = restarted_mgr
            .create_feature_worktree(98, "Live current run")
            .unwrap_err();
        assert!(matches!(err, WorktreeError::AlreadyExists(_)));
        assert!(live_current_path.exists());
        live_current.cleanup().unwrap();
    }

    #[test]
    fn same_pid_different_run_id_reaps_on_setup_reconstruct_and_holder_fallback() {
        let (_tmp, _origin, clone) = init_origin_and_clone();
        let wt_root = tempdir().unwrap();
        let shared_pid = std::process::id();

        let crashed_mgr = WorktreeManager::new(
            &clone,
            fabrica_core::worktree::agent_worktree_base_dir(wt_root.path(), "agent-alpha[bot]"),
            &[],
        )
        .unwrap()
        .with_holder(WorktreeHolder {
            agent_login: "agent-alpha[bot]".to_string(),
            run_id: "run-a".to_string(),
            pid: shared_pid,
        });

        let restarted_mgr = WorktreeManager::new(
            &clone,
            fabrica_core::worktree::agent_worktree_base_dir(wt_root.path(), "agent-alpha[bot]"),
            &[],
        )
        .unwrap()
        .with_holder(WorktreeHolder {
            agent_login: "agent-alpha[bot]".to_string(),
            run_id: "run-b".to_string(),
            pid: shared_pid,
        });

        // 1. create_feature_worktree reaps Run A's JSON-backed orphan on conflict.
        let orphaned_feat = crashed_mgr
            .create_feature_worktree(97, "Container restart setup")
            .unwrap();
        let orphaned_feat_path = orphaned_feat.path().to_path_buf();
        std::mem::forget(orphaned_feat);

        let recovered_feat = restarted_mgr
            .create_feature_worktree(97, "Container restart setup")
            .unwrap();
        assert!(!orphaned_feat_path.exists());
        assert_eq!(recovered_feat.reaped_worktrees().len(), 1);
        assert_eq!(
            recovered_feat.reaped_worktrees()[0].reason,
            WorktreeReapReason::DeadPid
        );
        assert_eq!(recovered_feat.reaped_worktrees()[0].owner_run_id, "run-a");
        assert_eq!(recovered_feat.reaped_worktrees()[0].owner_pid, shared_pid);
        recovered_feat.cleanup().unwrap();

        // 2. reconstruct_remote_pr_worktree reaps Run A's JSON-backed orphan on conflict.
        let orphaned_pr = crashed_mgr
            .create_feature_worktree(99, "Container restart pr")
            .unwrap();
        let pr_branch = orphaned_pr.branch().unwrap().to_string();
        std::fs::write(orphaned_pr.path().join("pr.txt"), "pushed\n").unwrap();
        git(orphaned_pr.path(), &["add", "pr.txt"]);
        git(orphaned_pr.path(), &["commit", "-m", "feat: pushed pr"]);
        push_branch_with_token(orphaned_pr.path(), &pr_branch, None).unwrap();
        let orphaned_pr_path = orphaned_pr.path().to_path_buf();
        std::mem::forget(orphaned_pr);

        let recovered_pr = restarted_mgr
            .reconstruct_remote_pr_worktree(&pr_branch)
            .unwrap();
        assert!(!orphaned_pr_path.exists());
        assert_eq!(recovered_pr.reaped_worktrees().len(), 1);
        assert_eq!(
            recovered_pr.reaped_worktrees()[0].reason,
            WorktreeReapReason::DeadPid
        );
        assert_eq!(recovered_pr.reaped_worktrees()[0].owner_run_id, "run-a");
        recovered_pr.cleanup().unwrap();

        // 3. <git-dir>/fabrica-holder fallback path when JSON owner metadata is absent.
        let fallback_orphan = crashed_mgr
            .create_feature_worktree(100, "Holder fallback reap")
            .unwrap();
        let fallback_orphan_path = fallback_orphan.path().to_path_buf();
        let fallback_orphan_local_branch = fallback_orphan.local_branch().unwrap().to_string();
        std::mem::forget(fallback_orphan);

        let meta_dir = resolve_owner_metadata_dir(&clone).unwrap();
        for entry in std::fs::read_dir(&meta_dir).unwrap().flatten() {
            std::fs::remove_file(entry.path()).unwrap();
        }

        let recovered_fallback = restarted_mgr
            .create_feature_worktree(100, "Holder fallback reap")
            .unwrap();
        assert!(!fallback_orphan_path.exists());
        assert_eq!(
            git(&clone, &["branch", "--list", &fallback_orphan_local_branch]),
            ""
        );
        assert_eq!(recovered_fallback.reaped_worktrees().len(), 1);
        assert_eq!(
            recovered_fallback.reaped_worktrees()[0].reason,
            WorktreeReapReason::DeadPid
        );
        assert_eq!(
            recovered_fallback.reaped_worktrees()[0].owner_run_id,
            "run-a"
        );
        recovered_fallback.cleanup().unwrap();
    }

    #[test]
    fn same_pid_different_run_id_from_different_agent_is_not_reaped() {
        let (_tmp, _origin, clone) = init_origin_and_clone();
        let wt_root = tempdir().unwrap();
        let shared_pid = std::process::id();

        let alpha_holder = WorktreeHolder {
            agent_login: "agent-alpha[bot]".to_string(),
            run_id: "alpha-run".to_string(),
            pid: shared_pid,
        };
        let beta_holder = WorktreeHolder {
            agent_login: "agent-beta[bot]".to_string(),
            run_id: "beta-run".to_string(),
            pid: shared_pid,
        };

        let alpha_mgr = WorktreeManager::new(
            &clone,
            fabrica_core::worktree::agent_worktree_base_dir(
                wt_root.path(),
                &alpha_holder.agent_login,
            ),
            &[],
        )
        .unwrap()
        .with_holder(alpha_holder.clone());
        let beta_mgr = WorktreeManager::new(
            &clone,
            fabrica_core::worktree::agent_worktree_base_dir(
                wt_root.path(),
                &beta_holder.agent_login,
            ),
            &[],
        )
        .unwrap()
        .with_holder(beta_holder);

        let alpha_wt = alpha_mgr
            .create_feature_worktree(101, "Different agent same pid")
            .unwrap();
        let alpha_path = alpha_wt.path().to_path_buf();
        let alpha_branch = alpha_wt.branch().unwrap().to_string();

        // Startup reap for beta must not touch alpha's same-PID worktree.
        assert_eq!(beta_mgr.reap_stale_own_worktrees().unwrap(), Vec::new());
        assert!(alpha_path.exists());

        // Branch conflict with JSON metadata must fail safe and preserve alpha's worktree.
        let err = beta_mgr
            .create_feature_worktree(101, "Different agent same pid")
            .unwrap_err();
        assert!(matches!(
            err,
            WorktreeError::AlreadyExists(ref conflict)
                if conflict.owner.as_ref() == Some(&alpha_holder)
                    && conflict.branch.as_deref() == Some(alpha_branch.as_str())
        ));
        assert!(alpha_path.exists());

        // Removing JSON metadata so only <git-dir>/fabrica-holder remains must also fail safe.
        let meta_dir = resolve_owner_metadata_dir(&clone).unwrap();
        for entry in std::fs::read_dir(&meta_dir).unwrap().flatten() {
            std::fs::remove_file(entry.path()).unwrap();
        }
        let fallback_err = beta_mgr
            .create_feature_worktree(101, "Different agent same pid")
            .unwrap_err();
        assert!(matches!(
            fallback_err,
            WorktreeError::AlreadyExists(ref conflict)
                if conflict.owner.as_ref() == Some(&alpha_holder)
        ));
        assert!(alpha_path.exists());
        alpha_wt.cleanup().unwrap();
    }

    #[test]
    fn non_main_default_branch_worktree_lifecycle_and_merge() {
        let root = tempdir().unwrap();
        let origin = root.path().join("origin.git");
        let seed = root.path().join("seed");
        let clone = root.path().join("clone");
        std::fs::create_dir_all(&origin).unwrap();
        std::fs::create_dir_all(&seed).unwrap();

        git(&origin, &["init", "--bare", "--initial-branch=master"]);
        git(&seed, &["init", "--initial-branch=master"]);
        git(&seed, &["config", "user.name", "Synthetic Test Bot"]);
        git(&seed, &["config", "user.email", "bot@example.invalid"]);
        std::fs::write(seed.join("README.md"), "master repo\n").unwrap();
        git(&seed, &["add", "README.md"]);
        git(&seed, &["commit", "-m", "chore: seed master"]);
        git(
            &seed,
            &["remote", "add", "origin", &origin.display().to_string()],
        );
        git(&seed, &["push", "-u", "origin", "master"]);

        git(
            root.path(),
            &[
                "clone",
                &origin.display().to_string(),
                &clone.display().to_string(),
            ],
        );
        git(&clone, &["config", "user.name", "Synthetic Test Bot"]);
        git(&clone, &["config", "user.email", "bot@example.invalid"]);

        // 1. resolve_local_default_branch detects `master` via origin/HEAD, and falls back to `main` when unset.
        assert_eq!(resolve_local_default_branch(&clone), "master");
        git(&clone, &["symbolic-ref", "-d", "refs/remotes/origin/HEAD"]);
        assert_eq!(resolve_local_default_branch(&clone), "main");

        let wt_root = tempdir().unwrap();
        let mgr = WorktreeManager::new(&clone, wt_root.path().join("agent"), &[])
            .unwrap()
            .with_default_branch("master");

        // 2. Detached readiness worktree and feature worktree work without any `main` branch.
        let detached = mgr.create_detached_at_origin_main("stage2").unwrap();
        assert_eq!(
            std::fs::read_to_string(detached.path().join("README.md")).unwrap(),
            "master repo\n"
        );
        detached.cleanup().unwrap();

        let feat = mgr
            .create_feature_worktree(108, "non-main-worktree")
            .unwrap();
        let pr_branch = feat.branch().unwrap().to_string();
        std::fs::write(feat.path().join("feature.txt"), "feature\n").unwrap();
        git(feat.path(), &["add", "feature.txt"]);
        git(feat.path(), &["commit", "-m", "feat: add feature"]);
        push_branch_with_token(feat.path(), &pr_branch, None).unwrap();
        let pr_sha = git(feat.path(), &["rev-parse", "HEAD"]);
        feat.cleanup().unwrap();

        // 3. Detached review worktree fetches the PR commit cleanly on a master repo.
        let review_wt = mgr
            .create_detached_review_worktree(42, &pr_sha, &pr_branch)
            .unwrap();
        assert_eq!(git(review_wt.path(), &["rev-parse", "HEAD"]), pr_sha);
        review_wt.cleanup().unwrap();

        // 4. Advance origin/master, reconstruct PR worktree, verify ancestor check + merge_origin_branch.
        std::fs::write(seed.join("upstream.txt"), "master advance\n").unwrap();
        git(&seed, &["add", "upstream.txt"]);
        git(&seed, &["commit", "-m", "chore: advance master"]);
        git(&seed, &["push", "origin", "master"]);

        let recon = mgr.reconstruct_remote_pr_worktree(&pr_branch).unwrap();
        assert!(!is_origin_branch_ancestor(recon.path(), "master").unwrap());
        let merge_res = merge_origin_branch(recon.path(), "master").unwrap();
        assert!(matches!(
            merge_res,
            MergeOriginMainResult::MergedCleanly { .. }
        ));
        assert!(is_origin_branch_ancestor(recon.path(), "master").unwrap());
        assert!(recon.path().join("upstream.txt").exists());
        recon.cleanup().unwrap();
    }

    fn base64_encode(input: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
        for chunk in input.chunks(3) {
            let b0 = u32::from(chunk[0]);
            let b1 = if chunk.len() > 1 {
                u32::from(chunk[1])
            } else {
                0
            };
            let b2 = if chunk.len() > 2 {
                u32::from(chunk[2])
            } else {
                0
            };
            let triple = (b0 << 16) | (b1 << 8) | b2;
            out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
            out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
            if chunk.len() > 1 {
                out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
            } else {
                out.push('=');
            }
            if chunk.len() > 2 {
                out.push(TABLE[(triple & 0x3f) as usize] as char);
            } else {
                out.push('=');
            }
        }
        out
    }

    #[test]
    fn http_fetch_authenticates_via_askpass_and_redacts_token_on_error() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::Mutex;

        let secret = "ghs_synthetic_fetch_token_9876543210";
        let expected_auth = format!(
            "Basic {}",
            base64_encode(format!("x-access-token:{secret}").as_bytes())
        );

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let captured_auth: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let captured_clone = Arc::clone(&captured_auth);

        let server = std::thread::spawn(move || {
            for _ in 0..2 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let auth_header = req.lines().find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("authorization")
                        .then(|| value.trim().to_string())
                });
                if let Some(auth) = auth_header {
                    captured_clone.lock().unwrap().push(auth);
                    let resp =
                        "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = stream.write_all(resp.as_bytes());
                    break;
                }
                let resp = "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"GitHub\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let repo_tmp = tempdir().unwrap();
        git(repo_tmp.path(), &["init", "--initial-branch=main"]);
        // Embed the secret in the remote URL so git's failure stderr echoes it, verifying redaction.
        let remote_url = format!("http://{addr}/owner/{secret}.git");
        git(repo_tmp.path(), &["remote", "add", "origin", &remote_url]);

        let token = SecretString::new(secret);
        let err = refresh_origin_main_with_token(repo_tmp.path(), Some(&token)).unwrap_err();
        server.join().unwrap();

        let seen = captured_auth.lock().unwrap();
        assert_eq!(
            seen.as_slice(),
            &[expected_auth],
            "git fetch must authenticate via ephemeral GIT_ASKPASS with x-access-token:<token>"
        );
        match err {
            WorktreeError::GitCommand { stderr, .. } => {
                assert!(
                    !stderr.contains(secret),
                    "WorktreeError::GitCommand stderr leaked raw token: {stderr}"
                );
                assert!(
                    stderr.contains("[REDACTED]"),
                    "expected redacted token marker in stderr: {stderr}"
                );
            }
            other => panic!("expected WorktreeError::GitCommand, got {other:?}"),
        }
    }

    #[test]
    fn strip_copilot_env_vars_removes_copilot_tokens_and_preserves_other_vars() {
        let mut cmd = Command::new("git");
        strip_copilot_env_vars(
            &mut cmd,
            vec![
                "COPILOT_GITHUB_TOKEN".to_string(),
                "COPILOT_PROVIDER_BASE_URL".to_string(),
                "COPILOT_PROVIDER_API_KEY".to_string(),
                "PATH".to_string(),
            ],
        );

        let envs: Vec<(String, Option<String>)> = cmd
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|val| val.to_string_lossy().into_owned()),
                )
            })
            .collect();

        assert!(envs.contains(&("COPILOT_GITHUB_TOKEN".to_string(), None)));
        assert!(envs.contains(&("COPILOT_PROVIDER_BASE_URL".to_string(), None)));
        assert!(envs.contains(&("COPILOT_PROVIDER_API_KEY".to_string(), None)));
        assert!(!envs.iter().any(|(k, _)| k == "PATH"));
    }

    #[test]
    fn worktree_manager_resolves_token_dynamically_per_fetch_and_falls_back_without_token() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let (_tmp, _origin, clone) = init_origin_and_clone();
        let wt_root = tempdir().unwrap();

        // Prepare a remote PR branch to exercise review + reconstruct fetches.
        let seed_mgr = WorktreeManager::new(&clone, wt_root.path().join("seed-wt"), &[]).unwrap();
        let seed_wt = seed_mgr
            .create_feature_worktree(107, "askpass fetch test")
            .unwrap();
        let pr_branch = seed_wt.branch().unwrap().to_string();
        std::fs::write(seed_wt.path().join("change.txt"), "hello\n").unwrap();
        git(
            seed_wt.path(),
            &["config", "user.name", "Synthetic Test Bot"],
        );
        git(
            seed_wt.path(),
            &["config", "user.email", "test-bot@example.invalid"],
        );
        git(seed_wt.path(), &["add", "change.txt"]);
        git(seed_wt.path(), &["commit", "-m", "feat: synthetic change"]);
        let pr_sha = git(seed_wt.path(), &["rev-parse", "HEAD"]);
        push_branch_with_token(seed_wt.path(), &pr_branch, None).unwrap();
        seed_wt.cleanup().unwrap();

        // 1. Without a token provider (local bare remote fallback), fetches succeed cleanly.
        let no_token_mgr =
            WorktreeManager::new(&clone, wt_root.path().join("no-token-wt"), &[]).unwrap();
        let wt_no_tok = no_token_mgr
            .create_detached_at_origin_main("fallback")
            .unwrap();
        wt_no_tok.cleanup().unwrap();

        // 2. With a dynamic token provider, every remote-fetching operation resolves a fresh token.
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_clone = Arc::clone(&calls);
        let provider: GitTokenProvider = Arc::new(move || {
            let n = calls_clone.fetch_add(1, Ordering::SeqCst) + 1;
            Ok(Some(SecretString::new(format!("ghs_dynamic_token_{n}"))))
        });

        let mgr = WorktreeManager::new(&clone, wt_root.path().join("auth-wt"), &[])
            .unwrap()
            .with_token_provider(provider);

        let detached = mgr.create_detached_at_origin_main("stage2").unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        detached.cleanup().unwrap();

        let review = mgr
            .create_detached_review_worktree(107, &pr_sha, &pr_branch)
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        review.cleanup().unwrap();

        let feature = mgr.create_feature_worktree(108, "next feature").unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        feature.cleanup().unwrap();

        let resumed = mgr.reconstruct_remote_pr_worktree(&pr_branch).unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 4);
        resumed.cleanup().unwrap();
    }

    #[test]
    fn reconstruct_remote_pr_worktree_and_push_succeed_alongside_human_checkout() {
        let (tmp, origin, clone) = init_origin_and_clone();
        let wt_root = tempdir().unwrap();

        let agent_mgr = WorktreeManager::new(
            &clone,
            fabrica_core::worktree::agent_worktree_base_dir(wt_root.path(), "agent-alpha[bot]"),
            &[],
        )
        .unwrap()
        .with_holder(WorktreeHolder {
            agent_login: "agent-alpha[bot]".to_string(),
            run_id: "alpha-run-402".to_string(),
            pid: std::process::id(),
        });

        // 1. Seed a remote PR branch on origin.
        let pr_branch = {
            let seed_wt = agent_mgr
                .create_feature_worktree(402, "pr checkout collision")
                .unwrap();
            let branch = seed_wt.branch().unwrap().to_string();
            std::fs::write(seed_wt.path().join("pr.txt"), "v1\n").unwrap();
            git(seed_wt.path(), &["add", "pr.txt"]);
            git(seed_wt.path(), &["commit", "-m", "feat: v1"]);
            push_branch_with_token(seed_wt.path(), &branch, None).unwrap();
            seed_wt.cleanup().unwrap();
            branch
        };

        // 2. Human checks out `refs/heads/<pr_branch>` into an unmanaged worktree.
        let human_wt = wt_root.path().join("human-pr-review");
        git(
            &clone,
            &[
                "worktree",
                "add",
                "--track",
                "-b",
                &pr_branch,
                &human_wt.display().to_string(),
                &format!("refs/remotes/origin/{pr_branch}"),
            ],
        );
        std::fs::write(human_wt.join("review-notes.txt"), "human review wip\n").unwrap();
        let human_head_sha = git(&human_wt, &["rev-parse", "HEAD"]);

        // 3. Agent reconstructs the PR worktree and pushes a new commit cleanly.
        let ephemeral_branch = {
            let recon = agent_mgr
                .reconstruct_remote_pr_worktree(&pr_branch)
                .unwrap();
            assert_eq!(recon.branch(), Some(pr_branch.as_str()));
            let local_branch = recon.local_branch().unwrap().to_string();
            assert!(local_branch.starts_with(&format!("{pr_branch}--fabrica-")));
            assert_ne!(local_branch, pr_branch);
            assert_eq!(
                git(recon.path(), &["rev-parse", "--abbrev-ref", "HEAD"]),
                local_branch
            );

            std::fs::write(recon.path().join("pr.txt"), "v2 from agent\n").unwrap();
            git(recon.path(), &["add", "pr.txt"]);
            git(
                recon.path(),
                &["commit", "-m", "fix: address review feedback"],
            );
            let v2_sha = git(recon.path(), &["rev-parse", "HEAD"]);
            push_branch_with_token(recon.path(), &pr_branch, None).unwrap();

            assert_eq!(
                git(
                    &origin,
                    &[
                        "--git-dir=.",
                        "rev-parse",
                        &format!("refs/heads/{pr_branch}")
                    ]
                ),
                v2_sha,
                "push_branch_with_token must advance origin/<remote_branch> from ephemeral local branch"
            );

            // 4. Non-force push safety: if someone else advances origin/<pr_branch>, agent push fails.
            let human_clone = tmp.path().join("human-pusher");
            git(
                tmp.path(),
                &[
                    "clone",
                    &origin.display().to_string(),
                    &human_clone.display().to_string(),
                ],
            );
            git(&human_clone, &["config", "user.name", "Synthetic Human"]);
            git(
                &human_clone,
                &["config", "user.email", "human@example.invalid"],
            );
            git(
                &human_clone,
                &["checkout", "-b", &pr_branch, &format!("origin/{pr_branch}")],
            );
            std::fs::write(human_clone.join("human_push.txt"), "newer remote commit\n").unwrap();
            git(&human_clone, &["add", "human_push.txt"]);
            git(
                &human_clone,
                &["commit", "-m", "feat: human push on remote"],
            );
            let remote_head_sha = git(&human_clone, &["rev-parse", "HEAD"]);
            git(&human_clone, &["push", "origin", &pr_branch]);

            std::fs::write(recon.path().join("diverged.txt"), "agent diverged\n").unwrap();
            git(recon.path(), &["add", "diverged.txt"]);
            git(recon.path(), &["commit", "-m", "feat: diverged commit"]);
            let push_err = push_branch_with_token(recon.path(), &pr_branch, None).unwrap_err();
            assert!(matches!(push_err, WorktreeError::GitCommand { .. }));
            assert_eq!(
                git(
                    &origin,
                    &[
                        "--git-dir=.",
                        "rev-parse",
                        &format!("refs/heads/{pr_branch}")
                    ]
                ),
                remote_head_sha,
                "non-force push must never overwrite newer remote commits"
            );

            local_branch
        }; // RAII Drop removes worktree and ephemeral local branch.

        // 5. Ephemeral branch is deleted; human worktree, WIP file, HEAD, and ref remain untouched.
        assert_eq!(git(&clone, &["branch", "--list", &ephemeral_branch]), "");
        assert!(human_wt.exists());
        assert_eq!(
            std::fs::read_to_string(human_wt.join("review-notes.txt")).unwrap(),
            "human review wip\n"
        );
        assert_eq!(git(&human_wt, &["rev-parse", "HEAD"]), human_head_sha);
        assert_eq!(
            git(&clone, &["rev-parse", &format!("refs/heads/{pr_branch}")]),
            human_head_sha
        );

        // 6. Also verify coexistence when the human checked out `<pr_branch>` in the main repo root.
        git(
            &clone,
            &[
                "worktree",
                "remove",
                "--force",
                &human_wt.display().to_string(),
            ],
        );
        git(&clone, &["checkout", &pr_branch]);
        let recon_main_checkout = agent_mgr
            .reconstruct_remote_pr_worktree(&pr_branch)
            .unwrap();
        assert_eq!(recon_main_checkout.branch(), Some(pr_branch.as_str()));
        let main_checkout_local = recon_main_checkout.local_branch().unwrap().to_string();
        recon_main_checkout.cleanup().unwrap();
        assert_eq!(git(&clone, &["branch", "--list", &main_checkout_local]), "");
        assert_eq!(
            git(&clone, &["rev-parse", "--abbrev-ref", "HEAD"]),
            pr_branch
        );
        assert_eq!(
            git(&clone, &["rev-parse", &format!("refs/heads/{pr_branch}")]),
            human_head_sha
        );
    }

    #[test]
    fn reaping_dead_fabrica_worktree_supports_legacy_metadata_and_preserves_unmanaged_branch() {
        let (_tmp, _origin, clone) = init_origin_and_clone();
        let wt_root = tempdir().unwrap();

        let live_pid = 77_001u32;
        let dead_pid = 77_999u32;

        // Case A: Dead Fabrica worktree (new metadata with `local_branch`) + coexisting human branch.
        let crashed_mgr = WorktreeManager::new(
            &clone,
            fabrica_core::worktree::agent_worktree_base_dir(wt_root.path(), "agent-alpha[bot]"),
            &[],
        )
        .unwrap()
        .with_holder(WorktreeHolder {
            agent_login: "agent-alpha[bot]".to_string(),
            run_id: "crashed-421".to_string(),
            pid: dead_pid,
        });
        let dead_wt = crashed_mgr
            .create_feature_worktree(421, "cattle with human ref")
            .unwrap();
        let branch_a = dead_wt.branch().unwrap().to_string();
        let dead_local_branch_a = dead_wt.local_branch().unwrap().to_string();
        let dead_path_a = dead_wt.path().to_path_buf();
        std::mem::forget(dead_wt);

        // Human creates an unmanaged local branch with the exact canonical name.
        git(&clone, &["checkout", "-b", &branch_a]);
        std::fs::write(clone.join("human_a.txt"), "keep\n").unwrap();
        git(&clone, &["add", "human_a.txt"]);
        git(&clone, &["commit", "-m", "wip: human branch"]);
        let human_sha_a = git(&clone, &["rev-parse", "HEAD"]);
        git(&clone, &["checkout", "main"]);

        let live_mgr = WorktreeManager::new(
            &clone,
            fabrica_core::worktree::agent_worktree_base_dir(wt_root.path(), "agent-alpha[bot]"),
            &[],
        )
        .unwrap()
        .with_holder(WorktreeHolder {
            agent_login: "agent-alpha[bot]".to_string(),
            run_id: "live-421".to_string(),
            pid: live_pid,
        })
        .with_pid_liveness_check(move |pid| pid == live_pid);

        let recovered_a = live_mgr
            .create_feature_worktree(421, "cattle with human ref")
            .unwrap();
        assert!(!dead_path_a.exists());
        assert_eq!(git(&clone, &["branch", "--list", &dead_local_branch_a]), "");
        assert_eq!(recovered_a.reaped_worktrees().len(), 1);
        assert_eq!(
            recovered_a.reaped_worktrees()[0].branch.as_deref(),
            Some(branch_a.as_str())
        );
        assert_eq!(
            git(&clone, &["rev-parse", &format!("refs/heads/{branch_a}")]),
            human_sha_a,
            "reaping ephemeral dead worktree must never delete unmanaged canonical local branch"
        );
        recovered_a.cleanup().unwrap();
        assert_eq!(
            git(&clone, &["rev-parse", &format!("refs/heads/{branch_a}")]),
            human_sha_a
        );

        // Case B: Legacy dead Fabrica worktree metadata omitting `local_branch` falls back to `branch`.
        let branch_b = issue_branch_name(422, "legacy metadata reap");
        let legacy_wt_path = wt_root.path().join("legacy-wt-422");
        git(
            &clone,
            &[
                "worktree",
                "add",
                "-b",
                &branch_b,
                &legacy_wt_path.display().to_string(),
                "origin/main",
            ],
        );
        let legacy_holder = WorktreeHolder {
            agent_login: "agent-alpha[bot]".to_string(),
            run_id: "legacy-run-422".to_string(),
            pid: dead_pid,
        };
        let legacy_git_dir = resolve_worktree_git_dir(&legacy_wt_path).unwrap();
        std::fs::write(
            legacy_git_dir.join(HOLDER_METADATA_FILE),
            legacy_holder.format_metadata(),
        )
        .unwrap();
        let meta_dir = resolve_owner_metadata_dir(&clone).unwrap();
        std::fs::create_dir_all(&meta_dir).unwrap();
        let legacy_meta = WorktreeOwnerMetadata {
            agent: legacy_holder.agent_login,
            pid: dead_pid,
            run_id: legacy_holder.run_id,
            worktree_path: canonicalize_best_effort(&legacy_wt_path),
            branch: Some(branch_b.clone()),
            local_branch: None,
            issue_number: Some(422),
            created_at: Utc::now(),
        };
        let legacy_meta_json = legacy_meta.to_json().unwrap();
        assert!(!legacy_meta_json.contains("local_branch"));
        std::fs::write(meta_dir.join("legacy-422.json"), legacy_meta_json).unwrap();

        let recovered_b = live_mgr
            .create_feature_worktree(422, "legacy metadata reap")
            .unwrap();
        assert!(!legacy_wt_path.exists());
        assert_eq!(
            git(&clone, &["branch", "--list", &branch_b]),
            "",
            "legacy metadata without local_branch must fall back to deleting canonical branch"
        );
        assert_eq!(recovered_b.reaped_worktrees().len(), 1);
        assert_eq!(
            recovered_b.reaped_worktrees()[0].reason,
            WorktreeReapReason::DeadPid
        );
        recovered_b.cleanup().unwrap();
    }

    #[test]
    fn concurrent_sibling_runners_serialize_canonical_branch_acquisition() {
        use std::sync::Barrier;

        let (_tmp, _origin, clone) = init_origin_and_clone();
        let wt_root = tempdir().unwrap();

        let alpha_holder = WorktreeHolder {
            agent_login: "agent-alpha[bot]".to_string(),
            run_id: "alpha-concurrent".to_string(),
            pid: std::process::id(),
        };
        let beta_holder = WorktreeHolder {
            agent_login: "agent-beta[bot]".to_string(),
            run_id: "beta-concurrent".to_string(),
            pid: std::process::id(),
        };

        let alpha_mgr = WorktreeManager::new(
            &clone,
            fabrica_core::worktree::agent_worktree_base_dir(
                wt_root.path(),
                &alpha_holder.agent_login,
            ),
            &[],
        )
        .unwrap()
        .with_holder(alpha_holder.clone());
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

        let meta_dir = resolve_owner_metadata_dir(&clone).unwrap();

        // 1. Concurrent `create_feature_worktree` across sibling runners on the same canonical branch.
        for round in 0..3u64 {
            let issue_num = 500 + round;
            let expected_branch = issue_branch_name(issue_num, "concurrent feature");
            let barrier = Arc::new(Barrier::new(2));

            let (alpha_res, beta_res) = std::thread::scope(|s| {
                let b1 = Arc::clone(&barrier);
                let m1 = alpha_mgr.clone();
                let t1 = s.spawn(move || {
                    b1.wait();
                    m1.create_feature_worktree(issue_num, "concurrent feature")
                });

                let b2 = Arc::clone(&barrier);
                let m2 = beta_mgr.clone();
                let t2 = s.spawn(move || {
                    b2.wait();
                    m2.create_feature_worktree(issue_num, "concurrent feature")
                });

                (t1.join().unwrap(), t2.join().unwrap())
            });

            let (winner_holder, winner_guard, loser_err) = match (alpha_res, beta_res) {
                (Ok(g), Err(e)) => (&alpha_holder, g, e),
                (Err(e), Ok(g)) => (&beta_holder, g, e),
                (Ok(g1), Ok(g2)) => {
                    let p1 = g1.path().display().to_string();
                    let p2 = g2.path().display().to_string();
                    let _ = g1.cleanup();
                    let _ = g2.cleanup();
                    panic!(
                        "both sibling runners acquired canonical branch '{expected_branch}' concurrently ({p1} and {p2})"
                    );
                }
                (Err(e1), Err(e2)) => {
                    panic!(
                        "expected exactly one runner to acquire '{expected_branch}', but both failed: {e1:?} / {e2:?}"
                    );
                }
            };

            match loser_err {
                WorktreeError::AlreadyExists(conflict) => {
                    assert_eq!(conflict.branch.as_deref(), Some(expected_branch.as_str()));
                    assert_eq!(
                        conflict.existing_worktree_path.as_deref(),
                        Some(winner_guard.path())
                    );
                    assert_eq!(conflict.owner.as_ref(), Some(winner_holder));
                    assert!(conflict.detail.contains(&winner_holder.agent_login));
                    assert!(conflict.detail.contains(&winner_holder.run_id));
                }
                other => panic!("expected AlreadyExists for losing runner, got {other:?}"),
            }

            let matching_branches: Vec<String> = git(
                &clone,
                &[
                    "branch",
                    "--list",
                    &format!("{expected_branch}{EPHEMERAL_BRANCH_MARKER}*"),
                ],
            )
            .lines()
            .map(|l| {
                l.trim()
                    .trim_start_matches("* ")
                    .trim_start_matches("+ ")
                    .to_string()
            })
            .filter(|l| !l.is_empty())
            .collect();
            assert_eq!(
                matching_branches,
                vec![winner_guard.local_branch().unwrap().to_string()],
                "only the winning runner should have an ephemeral local branch"
            );
            assert_eq!(
                std::fs::read_dir(&meta_dir).unwrap().count(),
                1,
                "only one owner metadata file should exist"
            );
            winner_guard.cleanup().unwrap();
        }

        // 2. Concurrent `reconstruct_remote_pr_worktree` across sibling runners on the same PR branch.
        let pr_branch = {
            let seed = alpha_mgr
                .create_feature_worktree(510, "concurrent reconstruct")
                .unwrap();
            let branch = seed.branch().unwrap().to_string();
            std::fs::write(seed.path().join("pr.txt"), "seed\n").unwrap();
            git(seed.path(), &["add", "pr.txt"]);
            git(seed.path(), &["commit", "-m", "feat: seed pr branch"]);
            push_branch_with_token(seed.path(), &branch, None).unwrap();
            seed.cleanup().unwrap();
            branch
        };

        for _ in 0..3 {
            let barrier = Arc::new(Barrier::new(2));
            let (alpha_res, beta_res) = std::thread::scope(|s| {
                let b1 = Arc::clone(&barrier);
                let m1 = alpha_mgr.clone();
                let br1 = pr_branch.clone();
                let t1 = s.spawn(move || {
                    b1.wait();
                    m1.reconstruct_remote_pr_worktree(&br1)
                });

                let b2 = Arc::clone(&barrier);
                let m2 = beta_mgr.clone();
                let br2 = pr_branch.clone();
                let t2 = s.spawn(move || {
                    b2.wait();
                    m2.reconstruct_remote_pr_worktree(&br2)
                });

                (t1.join().unwrap(), t2.join().unwrap())
            });

            let (winner_holder, winner_guard, loser_err) = match (alpha_res, beta_res) {
                (Ok(g), Err(e)) => (&alpha_holder, g, e),
                (Err(e), Ok(g)) => (&beta_holder, g, e),
                (Ok(g1), Ok(g2)) => {
                    let p1 = g1.path().display().to_string();
                    let p2 = g2.path().display().to_string();
                    let _ = g1.cleanup();
                    let _ = g2.cleanup();
                    panic!(
                        "both sibling runners reconstructed '{pr_branch}' concurrently ({p1} and {p2})"
                    );
                }
                (Err(e1), Err(e2)) => {
                    panic!(
                        "expected exactly one runner to reconstruct '{pr_branch}', but both failed: {e1:?} / {e2:?}"
                    );
                }
            };

            match loser_err {
                WorktreeError::AlreadyExists(conflict) => {
                    assert_eq!(conflict.branch.as_deref(), Some(pr_branch.as_str()));
                    assert_eq!(
                        conflict.existing_worktree_path.as_deref(),
                        Some(winner_guard.path())
                    );
                    assert_eq!(conflict.owner.as_ref(), Some(winner_holder));
                }
                other => panic!("expected AlreadyExists for losing runner, got {other:?}"),
            }

            assert_eq!(std::fs::read_dir(&meta_dir).unwrap().count(), 1);
            winner_guard.cleanup().unwrap();
        }
    }

    #[test]
    fn legacy_metadata_with_unrelated_branch_checkout_preserves_worktree_and_unrelated_branch() {
        let (_tmp, _origin, clone) = init_origin_and_clone();
        let wt_root = tempdir().unwrap();

        let live_pid = 88_001u32;
        let dead_pid = 88_999u32;

        // 1. Seed a legacy dead Fabrica worktree originally created on canonical branch A.
        let branch_a = issue_branch_name(423, "legacy branch a");
        let branch_b = issue_branch_name(424, "unrelated human b");
        let legacy_wt_path = wt_root.path().join("legacy-wt-423");
        git(
            &clone,
            &[
                "worktree",
                "add",
                "-b",
                &branch_a,
                &legacy_wt_path.display().to_string(),
                "origin/main",
            ],
        );

        let dead_holder = WorktreeHolder {
            agent_login: "agent-alpha[bot]".to_string(),
            run_id: "legacy-run-423".to_string(),
            pid: dead_pid,
        };
        let legacy_git_dir = resolve_worktree_git_dir(&legacy_wt_path).unwrap();
        std::fs::write(
            legacy_git_dir.join(HOLDER_METADATA_FILE),
            dead_holder.format_metadata(),
        )
        .unwrap();

        let meta_dir = resolve_owner_metadata_dir(&clone).unwrap();
        std::fs::create_dir_all(&meta_dir).unwrap();
        let legacy_meta = WorktreeOwnerMetadata {
            agent: dead_holder.agent_login.clone(),
            pid: dead_pid,
            run_id: dead_holder.run_id.clone(),
            worktree_path: canonicalize_best_effort(&legacy_wt_path),
            branch: Some(branch_a.clone()),
            local_branch: None,
            issue_number: Some(423),
            created_at: Utc::now(),
        };
        let legacy_meta_path = meta_dir.join("legacy-423.json");
        std::fs::write(&legacy_meta_path, legacy_meta.to_json().unwrap()).unwrap();

        // 2. Human repurposes the abandoned directory onto unrelated branch B with committed + WIP work.
        git(&legacy_wt_path, &["checkout", "-b", &branch_b]);
        std::fs::write(legacy_wt_path.join("human_committed.txt"), "human commit\n").unwrap();
        git(&legacy_wt_path, &["add", "human_committed.txt"]);
        git(&legacy_wt_path, &["commit", "-m", "feat: human work on B"]);
        let human_b_sha = git(&legacy_wt_path, &["rev-parse", "HEAD"]);
        std::fs::write(legacy_wt_path.join("human_wip.txt"), "uncommitted wip\n").unwrap();

        let live_mgr = WorktreeManager::new(
            &clone,
            fabrica_core::worktree::agent_worktree_base_dir(wt_root.path(), "agent-alpha[bot]"),
            &[],
        )
        .unwrap()
        .with_holder(WorktreeHolder {
            agent_login: "agent-alpha[bot]".to_string(),
            run_id: "live-run-423".to_string(),
            pid: live_pid,
        })
        .with_pid_liveness_check(move |pid| pid == live_pid);

        // 3. Requesting B while legacy JSON metadata for A still exists must not reap B via holder fallback.
        let wt_for_b_before = live_mgr
            .create_feature_worktree(424, "unrelated human b")
            .unwrap();
        assert_eq!(wt_for_b_before.reaped_worktrees(), []);
        wt_for_b_before.cleanup().unwrap();
        assert!(legacy_wt_path.exists());
        assert_eq!(
            git(&clone, &["rev-parse", &format!("refs/heads/{branch_b}")]),
            human_b_sha
        );

        // 4. Requesting A matches the legacy metadata: it must clean up recorded legacy branch A
        //    while preserving the mismatched worktree, unrelated branch B, and all human work.
        let wt_for_a = live_mgr
            .create_feature_worktree(423, "legacy branch a")
            .unwrap();
        assert_eq!(wt_for_a.branch(), Some(branch_a.as_str()));
        assert_eq!(
            wt_for_a.reaped_worktrees(),
            [],
            "preserved mismatched worktree must not be reported as reaped"
        );
        assert_eq!(
            git(&clone, &["branch", "--list", &branch_a]),
            "",
            "recorded legacy canonical branch A must be deleted when unattached"
        );
        assert!(
            legacy_wt_path.exists(),
            "worktree switched to unrelated branch B must remain untouched"
        );
        assert_eq!(
            git(&legacy_wt_path, &["rev-parse", "--abbrev-ref", "HEAD"]),
            branch_b
        );
        assert_eq!(
            git(&clone, &["rev-parse", &format!("refs/heads/{branch_b}")]),
            human_b_sha,
            "unrelated human branch B must remain untouched"
        );
        assert_eq!(
            std::fs::read_to_string(legacy_wt_path.join("human_committed.txt")).unwrap(),
            "human commit\n"
        );
        assert_eq!(
            std::fs::read_to_string(legacy_wt_path.join("human_wip.txt")).unwrap(),
            "uncommitted wip\n"
        );
        assert!(
            !legacy_meta_path.exists(),
            "stale legacy metadata should be removed"
        );
        assert!(
            !legacy_git_dir.join(HOLDER_METADATA_FILE).exists(),
            "stale fabrica-holder should be removed from preserved mismatched worktree"
        );
        wt_for_a.cleanup().unwrap();

        // 5. Requesting B after stale metadata cleanup still preserves legacy_wt_path and branch B.
        let wt_for_b_after = live_mgr
            .create_feature_worktree(424, "unrelated human b")
            .unwrap();
        assert_eq!(wt_for_b_after.reaped_worktrees(), []);
        wt_for_b_after.cleanup().unwrap();
        assert!(legacy_wt_path.exists());
        assert_eq!(
            git(&clone, &["rev-parse", &format!("refs/heads/{branch_b}")]),
            human_b_sha
        );

        // 6. Startup reaping must also preserve a dead detached worktree that was switched to a branch.
        let dead_detached_mgr = WorktreeManager::new(
            &clone,
            fabrica_core::worktree::agent_worktree_base_dir(wt_root.path(), "agent-alpha[bot]"),
            &[],
        )
        .unwrap()
        .with_holder(WorktreeHolder {
            agent_login: "agent-alpha[bot]".to_string(),
            run_id: "dead-detached-run".to_string(),
            pid: dead_pid,
        });
        let dead_detached = dead_detached_mgr
            .create_detached_at_origin_main("stage2")
            .unwrap();
        let detached_path = dead_detached.path().to_path_buf();
        std::mem::forget(dead_detached);

        let branch_c = "feat/human-reused-detached";
        git(&detached_path, &["checkout", "-b", branch_c]);
        std::fs::write(detached_path.join("notes.txt"), "keep detached\n").unwrap();
        let detached_c_sha = git(&detached_path, &["rev-parse", "HEAD"]);

        let startup_reaped = live_mgr.reap_stale_own_worktrees().unwrap();
        assert_eq!(startup_reaped, Vec::new());
        assert!(detached_path.exists());
        assert_eq!(
            git(&detached_path, &["rev-parse", "--abbrev-ref", "HEAD"]),
            branch_c
        );
        assert_eq!(
            git(&clone, &["rev-parse", &format!("refs/heads/{branch_c}")]),
            detached_c_sha
        );
        assert_eq!(
            std::fs::read_to_string(detached_path.join("notes.txt")).unwrap(),
            "keep detached\n"
        );

        // Cleanup human test worktrees.
        git(
            &clone,
            &[
                "worktree",
                "remove",
                "--force",
                &legacy_wt_path.display().to_string(),
            ],
        );
        git(&clone, &["branch", "-D", &branch_b]);
        git(
            &clone,
            &[
                "worktree",
                "remove",
                "--force",
                &detached_path.display().to_string(),
            ],
        );
        git(&clone, &["branch", "-D", branch_c]);
    }

    #[test]
    fn stale_owner_metadata_preserves_unregistered_reused_directory_and_git_metadata() {
        let (_tmp, _origin, clone) = init_origin_and_clone();
        let wt_root = tempdir().unwrap();

        let live_pid = 91_001u32;
        let dead_pid = 91_999u32;

        let dead_mgr = WorktreeManager::new(
            &clone,
            fabrica_core::worktree::agent_worktree_base_dir(wt_root.path(), "agent-alpha[bot]"),
            &[],
        )
        .unwrap()
        .with_holder(WorktreeHolder {
            agent_login: "agent-alpha[bot]".to_string(),
            run_id: "dead-run-425".to_string(),
            pid: dead_pid,
        });

        let live_mgr = WorktreeManager::new(
            &clone,
            fabrica_core::worktree::agent_worktree_base_dir(wt_root.path(), "agent-alpha[bot]"),
            &[],
        )
        .unwrap()
        .with_holder(WorktreeHolder {
            agent_login: "agent-alpha[bot]".to_string(),
            run_id: "live-run-425".to_string(),
            pid: live_pid,
        })
        .with_pid_liveness_check(move |pid| pid == live_pid);

        // Case 1: Dead Fabrica worktree removed via `git worktree remove` (leaving stale owner JSON),
        // then directory is reused for an independent Git checkout with human commits + WIP.
        let crashed_wt = dead_mgr
            .create_feature_worktree(425, "reused independent checkout")
            .unwrap();
        let reused_path = crashed_wt.path().to_path_buf();
        let stale_local_branch = crashed_wt.local_branch().unwrap().to_string();
        let stale_meta_path = crashed_wt.metadata_path.clone().unwrap();
        std::mem::forget(crashed_wt);

        git(
            &clone,
            &[
                "worktree",
                "remove",
                "--force",
                &reused_path.display().to_string(),
            ],
        );
        assert!(!reused_path.exists());
        assert!(stale_meta_path.exists());

        // Developer creates an independent Git repo at the exact same directory path.
        std::fs::create_dir_all(&reused_path).unwrap();
        git(&reused_path, &["init", "--initial-branch=main"]);
        git(&reused_path, &["config", "user.name", "Human Dev"]);
        git(
            &reused_path,
            &["config", "user.email", "dev@example.invalid"],
        );
        std::fs::write(reused_path.join("human_committed.txt"), "human commit\n").unwrap();
        git(&reused_path, &["add", "human_committed.txt"]);
        git(
            &reused_path,
            &["commit", "-m", "feat: independent human work"],
        );
        let independent_head = git(&reused_path, &["rev-parse", "HEAD"]);
        std::fs::write(reused_path.join("human_wip.txt"), "uncommitted human wip\n").unwrap();
        let independent_git_sentinel = reused_path.join(".git").join(HOLDER_METADATA_FILE);
        std::fs::write(&independent_git_sentinel, "do-not-touch-independent-git\n").unwrap();

        let fresh_wt = live_mgr
            .create_feature_worktree(425, "reused independent checkout")
            .unwrap();
        assert_eq!(
            fresh_wt.reaped_worktrees(),
            [],
            "preserved unregistered directory must not be reported as reaped"
        );
        assert!(
            reused_path.exists(),
            "independent checkout reusing a removed Fabrica path must not be deleted"
        );
        assert_eq!(
            std::fs::read_to_string(reused_path.join("human_committed.txt")).unwrap(),
            "human commit\n"
        );
        assert_eq!(
            std::fs::read_to_string(reused_path.join("human_wip.txt")).unwrap(),
            "uncommitted human wip\n"
        );
        assert_eq!(
            git(&reused_path, &["rev-parse", "HEAD"]),
            independent_head,
            "independent checkout HEAD must remain untouched"
        );
        assert_eq!(
            std::fs::read_to_string(&independent_git_sentinel).unwrap(),
            "do-not-touch-independent-git\n",
            "Git metadata inside an unregistered checkout must not be modified"
        );
        assert!(
            !stale_meta_path.exists(),
            "stale owner JSON record should be removed"
        );
        assert_eq!(
            git(&clone, &["branch", "--list", &stale_local_branch]),
            "",
            "unattached stale ephemeral branch in clone should still be cleaned up"
        );
        fresh_wt.cleanup().unwrap();

        // Case 2: Dead Fabrica worktree removed via `rm -rf` WITHOUT `git worktree prune`
        // (so clone's worktree registry still lists the path), then replaced with an independent
        // Git checkout; startup reaping must still preserve it and its Git metadata.
        let unpruned_wt = dead_mgr
            .create_feature_worktree(426, "unpruned independent checkout")
            .unwrap();
        let unpruned_path = unpruned_wt.path().to_path_buf();
        let unpruned_meta_path = unpruned_wt.metadata_path.clone().unwrap();
        std::mem::forget(unpruned_wt);

        std::fs::remove_dir_all(&unpruned_path).unwrap();
        std::fs::create_dir_all(&unpruned_path).unwrap();
        git(&unpruned_path, &["init", "--initial-branch=main"]);
        git(&unpruned_path, &["config", "user.name", "Human Dev"]);
        git(
            &unpruned_path,
            &["config", "user.email", "dev@example.invalid"],
        );
        std::fs::write(unpruned_path.join("wip.txt"), "keep unpruned wip\n").unwrap();
        let unpruned_git_sentinel = unpruned_path.join(".git").join(HOLDER_METADATA_FILE);
        let sentinel_holder = WorktreeHolder {
            agent_login: "agent-alpha[bot]".to_string(),
            run_id: "unrelated-holder".to_string(),
            pid: dead_pid,
        }
        .format_metadata();
        std::fs::write(&unpruned_git_sentinel, &sentinel_holder).unwrap();

        let startup_reaped = live_mgr.reap_stale_own_worktrees().unwrap();
        assert_eq!(startup_reaped, Vec::new());
        assert!(unpruned_path.exists());
        assert_eq!(
            std::fs::read_to_string(unpruned_path.join("wip.txt")).unwrap(),
            "keep unpruned wip\n"
        );
        assert_eq!(
            std::fs::read_to_string(&unpruned_git_sentinel).unwrap(),
            sentinel_holder
        );
        assert!(!unpruned_meta_path.exists());

        // Subsequent setup for the same canonical branch must also ignore the unpruned
        // independent checkout during holder-fallback scanning and leave it untouched.
        let fresh_426 = live_mgr
            .create_feature_worktree(426, "unpruned independent checkout")
            .unwrap();
        assert_eq!(fresh_426.reaped_worktrees(), []);
        assert!(unpruned_path.exists());
        assert_eq!(
            std::fs::read_to_string(unpruned_path.join("wip.txt")).unwrap(),
            "keep unpruned wip\n"
        );
        assert_eq!(
            std::fs::read_to_string(&unpruned_git_sentinel).unwrap(),
            sentinel_holder
        );
        fresh_426.cleanup().unwrap();

        // Case 3: Removed Fabrica worktree replaced with a plain non-Git directory.
        let plain_wt = dead_mgr
            .create_detached_at_origin_main("plain-dir-reuse")
            .unwrap();
        let plain_path = plain_wt.path().to_path_buf();
        let plain_meta_path = plain_wt.metadata_path.clone().unwrap();
        std::mem::forget(plain_wt);

        git(
            &clone,
            &[
                "worktree",
                "remove",
                "--force",
                &plain_path.display().to_string(),
            ],
        );
        std::fs::create_dir_all(&plain_path).unwrap();
        std::fs::write(plain_path.join("notes.txt"), "plain human directory\n").unwrap();

        let plain_reaped = live_mgr.reap_stale_own_worktrees().unwrap();
        assert_eq!(plain_reaped, Vec::new());
        assert!(plain_path.exists());
        assert_eq!(
            std::fs::read_to_string(plain_path.join("notes.txt")).unwrap(),
            "plain human directory\n"
        );
        assert!(!plain_meta_path.exists());
    }

    #[test]
    fn stale_owner_metadata_preserves_same_clone_replacement_worktrees() {
        let (_tmp, _origin, clone) = init_origin_and_clone();
        let wt_root = tempdir().unwrap();

        let live_pid = 92_001u32;
        let dead_pid = 92_999u32;

        let dead_mgr = WorktreeManager::new(
            &clone,
            fabrica_core::worktree::agent_worktree_base_dir(wt_root.path(), "agent-alpha[bot]"),
            &[],
        )
        .unwrap()
        .with_holder(WorktreeHolder {
            agent_login: "agent-alpha[bot]".to_string(),
            run_id: "dead-run-replacement".to_string(),
            pid: dead_pid,
        });

        let live_mgr = WorktreeManager::new(
            &clone,
            fabrica_core::worktree::agent_worktree_base_dir(wt_root.path(), "agent-alpha[bot]"),
            &[],
        )
        .unwrap()
        .with_holder(WorktreeHolder {
            agent_login: "agent-alpha[bot]".to_string(),
            run_id: "live-run-replacement".to_string(),
            pid: live_pid,
        })
        .with_pid_liveness_check(move |pid| pid == live_pid);

        // Case 1: Crashed detached Fabrica worktree removed via `git worktree remove` (leaving
        // stale JSON behind), then developer creates `git worktree add --detach` at the same path
        // in the same clone with uncommitted WIP. Startup reaping must preserve it.
        let dead_detached = dead_mgr
            .create_detached_at_origin_main("detached-reuse")
            .unwrap();
        let detached_path = dead_detached.path().to_path_buf();
        let detached_meta_path = dead_detached.metadata_path.clone().unwrap();
        std::mem::forget(dead_detached);

        git(
            &clone,
            &[
                "worktree",
                "remove",
                "--force",
                &detached_path.display().to_string(),
            ],
        );
        assert!(!detached_path.exists());
        assert!(detached_meta_path.exists());

        git(
            &clone,
            &[
                "worktree",
                "add",
                "--detach",
                &detached_path.display().to_string(),
                "HEAD",
            ],
        );
        std::fs::write(detached_path.join("human_wip.txt"), "detached human wip\n").unwrap();
        let detached_head = git(&detached_path, &["rev-parse", "HEAD"]);

        let startup_reaped = live_mgr.reap_stale_own_worktrees().unwrap();
        assert_eq!(
            startup_reaped,
            Vec::new(),
            "replacement detached human worktree must not be reported as reaped"
        );
        assert!(
            detached_path.exists(),
            "replacement detached human worktree must survive startup reaping"
        );
        assert_eq!(
            std::fs::read_to_string(detached_path.join("human_wip.txt")).unwrap(),
            "detached human wip\n"
        );
        assert_eq!(git(&detached_path, &["rev-parse", "HEAD"]), detached_head);
        assert!(
            !detached_meta_path.exists(),
            "stale JSON metadata for replaced detached path should be cleaned up"
        );

        git(
            &clone,
            &[
                "worktree",
                "remove",
                "--force",
                &detached_path.display().to_string(),
            ],
        );

        // Case 2: Crashed legacy-branch Fabrica worktree removed via `git worktree remove`
        // (leaving stale JSON without `local_branch`), then developer creates a replacement
        // worktree in the same clone on that legacy branch with committed + uncommitted WIP.
        let legacy_branch = issue_branch_name(427, "legacy replacement checkout");
        let legacy_path = wt_root.path().join("legacy-wt-427");
        git(
            &clone,
            &[
                "worktree",
                "add",
                "-b",
                &legacy_branch,
                &legacy_path.display().to_string(),
                "origin/main",
            ],
        );
        let meta_dir = resolve_owner_metadata_dir(&clone).unwrap();
        std::fs::create_dir_all(&meta_dir).unwrap();
        let legacy_meta_path = meta_dir.join("legacy-427.json");
        let legacy_meta = WorktreeOwnerMetadata {
            agent: "agent-alpha[bot]".to_string(),
            pid: dead_pid,
            run_id: "legacy-run-427".to_string(),
            worktree_path: canonicalize_best_effort(&legacy_path),
            branch: Some(legacy_branch.clone()),
            local_branch: None,
            issue_number: Some(427),
            created_at: Utc::now(),
        };
        std::fs::write(&legacy_meta_path, legacy_meta.to_json().unwrap()).unwrap();

        // Remove the old Fabrica worktree, then create an unmanaged human replacement on the same branch.
        git(
            &clone,
            &[
                "worktree",
                "remove",
                "--force",
                &legacy_path.display().to_string(),
            ],
        );
        git(
            &clone,
            &[
                "worktree",
                "add",
                &legacy_path.display().to_string(),
                &legacy_branch,
            ],
        );
        std::fs::write(legacy_path.join("human_legacy.txt"), "legacy commit\n").unwrap();
        git(&legacy_path, &["add", "human_legacy.txt"]);
        git(
            &legacy_path,
            &["commit", "-m", "feat: human commit on legacy branch"],
        );
        let human_legacy_sha = git(&legacy_path, &["rev-parse", "HEAD"]);
        std::fs::write(legacy_path.join("human_wip.txt"), "legacy wip\n").unwrap();

        let fresh_427 = live_mgr
            .create_feature_worktree(427, "legacy replacement checkout")
            .unwrap();
        assert_eq!(fresh_427.reaped_worktrees(), []);
        assert!(
            legacy_path.exists(),
            "replacement worktree on recorded legacy branch must survive reaping"
        );
        assert_eq!(
            std::fs::read_to_string(legacy_path.join("human_wip.txt")).unwrap(),
            "legacy wip\n"
        );
        assert_eq!(
            git(
                &clone,
                &["rev-parse", &format!("refs/heads/{legacy_branch}")]
            ),
            human_legacy_sha,
            "recorded legacy branch checked out in replacement worktree must remain untouched"
        );
        assert!(!legacy_meta_path.exists());
        fresh_427.cleanup().unwrap();

        git(
            &clone,
            &[
                "worktree",
                "remove",
                "--force",
                &legacy_path.display().to_string(),
            ],
        );
        git(&clone, &["branch", "-D", &legacy_branch]);

        // Case 3: Replacement linked worktree at the same path carries a DIFFERENT Fabrica
        // runner identity (`fabrica-holder` + JSON). Reaping the older dead record must preserve
        // the replacement worktree, its `fabrica-holder`, and its own JSON metadata.
        let old_detached = dead_mgr
            .create_detached_at_origin_main("runner-reuse")
            .unwrap();
        let shared_path = old_detached.path().to_path_buf();
        let old_meta_path = old_detached.metadata_path.clone().unwrap();
        std::mem::forget(old_detached);

        git(
            &clone,
            &[
                "worktree",
                "remove",
                "--force",
                &shared_path.display().to_string(),
            ],
        );
        git(
            &clone,
            &[
                "worktree",
                "add",
                "--detach",
                &shared_path.display().to_string(),
                "HEAD",
            ],
        );
        let new_holder = WorktreeHolder {
            agent_login: "agent-alpha[bot]".to_string(),
            run_id: "live-run-replacement".to_string(),
            pid: live_pid,
        };
        let new_git_dir = resolve_worktree_git_dir(&shared_path).unwrap();
        let new_holder_path = new_git_dir.join(HOLDER_METADATA_FILE);
        let new_holder_raw = new_holder.format_metadata();
        std::fs::write(&new_holder_path, &new_holder_raw).unwrap();
        let new_meta_path = meta_dir.join("live-replacement.json");
        let new_meta = WorktreeOwnerMetadata {
            agent: new_holder.agent_login,
            pid: new_holder.pid,
            run_id: new_holder.run_id,
            worktree_path: canonicalize_best_effort(&shared_path),
            branch: None,
            local_branch: None,
            issue_number: None,
            created_at: Utc::now(),
        };
        std::fs::write(&new_meta_path, new_meta.to_json().unwrap()).unwrap();
        std::fs::write(shared_path.join("live_wip.txt"), "live runner wip\n").unwrap();

        let reaped_mismatched = live_mgr.reap_stale_own_worktrees().unwrap();
        assert_eq!(reaped_mismatched, Vec::new());
        assert!(shared_path.exists());
        assert_eq!(
            std::fs::read_to_string(shared_path.join("live_wip.txt")).unwrap(),
            "live runner wip\n"
        );
        assert_eq!(
            std::fs::read_to_string(&new_holder_path).unwrap(),
            new_holder_raw,
            "replacement worktree's own fabrica-holder must remain untouched"
        );
        assert!(
            new_meta_path.exists(),
            "replacement runner's own JSON metadata must remain untouched"
        );
        assert!(
            !old_meta_path.exists(),
            "stale JSON metadata for dead runner should be removed"
        );

        let _ = std::fs::remove_file(&new_meta_path);
        git(
            &clone,
            &[
                "worktree",
                "remove",
                "--force",
                &shared_path.display().to_string(),
            ],
        );
    }
}
