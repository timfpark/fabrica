use std::fmt::Write as _;
use std::path::{Path, PathBuf};

const MAX_SLUG_LEN: usize = 48;
const MAX_AGENT_DIR_LEN: usize = 64;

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

/// Derives a per-agent worktree base directory under `root` so multiple agents sharing a host
/// do not collide on worktree paths.
pub fn agent_worktree_base_dir(root: &Path, agent_login: &str) -> PathBuf {
    let mut segment = String::new();
    let mut prev_dash = false;

    for ch in agent_login.trim().trim_start_matches('@').chars() {
        if ch.is_ascii_alphanumeric() {
            segment.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !segment.is_empty() {
            segment.push('-');
            prev_dash = true;
        }
    }

    let trimmed = segment.trim_matches('-');
    let bounded = if trimmed.len() > MAX_AGENT_DIR_LEN {
        trimmed[..MAX_AGENT_DIR_LEN].trim_matches('-')
    } else {
        trimmed
    };
    let final_segment = if bounded.is_empty() { "agent" } else { bounded };
    root.join(final_segment)
}

/// Holder metadata recorded in a worktree's Git admin directory (`<git-dir>/fabrica-holder`)
/// so peer runners sharing a repository clone can identify the owning agent in diagnostics
/// without dirtying the working tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeHolder {
    pub agent_login: String,
    pub run_id: String,
    pub pid: u32,
}

impl WorktreeHolder {
    pub fn format_metadata(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "agent_login={}", single_line_field(&self.agent_login));
        let _ = writeln!(out, "run_id={}", single_line_field(&self.run_id));
        let _ = writeln!(out, "pid={}", self.pid);
        out
    }

    pub fn parse_metadata(raw: &str) -> Option<Self> {
        let mut agent_login = None;
        let mut run_id = None;
        let mut pid = None;

        for line in raw.lines() {
            let trimmed = line.trim();
            if let Some(val) = trimmed.strip_prefix("agent_login=") {
                let v = val.trim();
                if !v.is_empty() {
                    agent_login = Some(v.to_string());
                }
            } else if let Some(val) = trimmed.strip_prefix("run_id=") {
                let v = val.trim();
                if !v.is_empty() {
                    run_id = Some(v.to_string());
                }
            } else if let Some(val) = trimmed.strip_prefix("pid=") {
                pid = val.trim().parse::<u32>().ok();
            }
        }

        Some(Self {
            agent_login: agent_login?,
            run_id: run_id?,
            pid: pid?,
        })
    }

    pub fn display_summary(&self) -> String {
        let login = self.agent_login.trim();
        let formatted_login = if login.starts_with('@') {
            login.to_string()
        } else {
            format!("@{login}")
        };
        format!(
            "{formatted_login} (run_id={}, pid={})",
            self.run_id.trim(),
            self.pid
        )
    }
}

fn single_line_field(value: &str) -> String {
    value
        .chars()
        .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
        .collect::<String>()
        .trim()
        .to_string()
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

    #[test]
    fn derives_per_agent_worktree_base_dir() {
        let root = Path::new("/tmp/fabrica-worktrees");
        assert_eq!(
            agent_worktree_base_dir(root, "timfpark-agent-alejandro[bot]"),
            PathBuf::from("/tmp/fabrica-worktrees/timfpark-agent-alejandro-bot")
        );
        assert_eq!(
            agent_worktree_base_dir(root, "@timfpark-agent-beatriz[bot]"),
            PathBuf::from("/tmp/fabrica-worktrees/timfpark-agent-beatriz-bot")
        );
        assert_eq!(
            agent_worktree_base_dir(root, "   "),
            PathBuf::from("/tmp/fabrica-worktrees/agent")
        );
    }

    #[test]
    fn worktree_holder_metadata_roundtrips() {
        let holder = WorktreeHolder {
            agent_login: "agent-beta[bot]".to_string(),
            run_id: "run-1234".to_string(),
            pid: 4242,
        };
        let raw = holder.format_metadata();
        assert_eq!(WorktreeHolder::parse_metadata(&raw), Some(holder.clone()));
        assert_eq!(
            holder.display_summary(),
            "@agent-beta[bot] (run_id=run-1234, pid=4242)"
        );
    }
}
