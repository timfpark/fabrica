use std::path::{Path, PathBuf};

const MAX_SLUG_LEN: usize = 48;

/// Builds a canonical ADR 0002 feature branch name: `issue/<n>-<slug>`.
pub fn issue_branch_name(issue_number: u64, title_or_slug: &str) -> String {
    let mut slug = String::new();
    let mut prev_dash = false;

    for ch in title_or_slug.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !slug.is_empty() {
            slug.push('-');
            prev_dash = true;
        }
    }

    let trimmed = slug.trim_matches('-');
    let bounded = if trimmed.len() > MAX_SLUG_LEN {
        let prefix = &trimmed[..MAX_SLUG_LEN];
        match prefix.rfind('-') {
            Some(idx) if idx > 0 => &prefix[..idx],
            _ => prefix,
        }
    } else {
        trimmed
    };
    let final_slug = if bounded.is_empty() { "work" } else { bounded };
    format!("issue/{issue_number}-{final_slug}")
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WorktreePathError {
    #[error(
        "worktree base directory '{worktree_base}' must not be inside or equal to repository root '{repo_root}'"
    )]
    InsideRepoRoot {
        worktree_base: PathBuf,
        repo_root: PathBuf,
    },

    #[error(
        "worktree base directory '{worktree_base}' is inside trusted parent folder '{trusted_dir}' (ADR 0003 requires untrusted-folder execution)"
    )]
    InsideTrustedParent {
        worktree_base: PathBuf,
        trusted_dir: PathBuf,
    },
}

/// Verifies ADR 0003 untrusted-folder placement: worktrees must live outside both the main
/// repository root and any previously trusted parent directories.
pub fn validate_worktree_base_dir(
    worktree_base: &Path,
    repo_root: &Path,
    trusted_dirs: &[PathBuf],
) -> Result<(), WorktreePathError> {
    if worktree_base.starts_with(repo_root) {
        return Err(WorktreePathError::InsideRepoRoot {
            worktree_base: worktree_base.to_path_buf(),
            repo_root: repo_root.to_path_buf(),
        });
    }

    for trusted in trusted_dirs {
        if !trusted.as_os_str().is_empty() && worktree_base.starts_with(trusted) {
            return Err(WorktreePathError::InsideTrustedParent {
                worktree_base: worktree_base.to_path_buf(),
                trusted_dir: trusted.clone(),
            });
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_issue_branch_slugs_deterministically() {
        assert_eq!(
            issue_branch_name(
                8,
                "Bootstrap Issue Agent runner skeleton, .fabrica/config.yml"
            ),
            "issue/8-bootstrap-issue-agent-runner-skeleton-fabrica"
        );
        assert_eq!(issue_branch_name(42, "!!!"), "issue/42-work");
    }

    #[test]
    fn rejects_worktree_inside_repo_or_trusted_parent() {
        let repo = Path::new("/Users/dev/fabrica");
        let trusted = vec![PathBuf::from("/Users/dev")];

        assert!(matches!(
            validate_worktree_base_dir(Path::new("/Users/dev/fabrica/.worktrees"), repo, &trusted),
            Err(WorktreePathError::InsideRepoRoot { .. })
        ));
        assert!(matches!(
            validate_worktree_base_dir(Path::new("/Users/dev/worktrees"), repo, &trusted),
            Err(WorktreePathError::InsideTrustedParent { .. })
        ));
        assert!(
            validate_worktree_base_dir(Path::new("/tmp/fabrica-worktrees"), repo, &trusted).is_ok()
        );
    }
}
