use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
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
    root.join(agent_segment(agent_login))
}

pub(crate) fn agent_segment(agent_login: &str) -> String {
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
    final_segment.to_owned()
}

/// Case-insensitive GitHub login comparison ignoring optional leading `@`.
pub fn agent_logins_match(a: &str, b: &str) -> bool {
    a.trim()
        .trim_start_matches('@')
        .eq_ignore_ascii_case(b.trim().trim_start_matches('@'))
}

/// Extracts an issue number from a canonical `issue/<n>-<slug>` (or `issue/<n>`) branch name.
pub fn parse_issue_number_from_branch(branch: &str) -> Option<u64> {
    let rest = branch.trim().strip_prefix("issue/")?;
    let digits = rest.split('-').next()?;
    if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    digits.parse::<u64>().ok()
}

/// Lightweight owner metadata recorded outside the tracked working tree (under
/// `<git-common-dir>/fabrica-worktrees/`) so Fabrica runners can distinguish dead
/// Fabrica-owned worktrees ("cattle") from live sibling-agent or human worktrees.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeOwnerMetadata {
    pub agent: String,
    pub pid: u32,
    pub run_id: String,
    pub worktree_path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue_number: Option<u64>,
    pub created_at: DateTime<Utc>,
}

impl WorktreeOwnerMetadata {
    pub fn to_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string_pretty(self)
    }

    pub fn from_json(raw: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(raw)
    }

    pub fn to_holder(&self) -> WorktreeHolder {
        WorktreeHolder {
            agent_login: self.agent.clone(),
            run_id: self.run_id.clone(),
            pid: self.pid,
        }
    }
}

/// Why a stale Fabrica-owned worktree was automatically reaped as cattle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorktreeReapReason {
    DeadPid,
    MissingDirectory,
}

impl WorktreeReapReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DeadPid => "dead_pid",
            Self::MissingDirectory => "missing_directory",
        }
    }
}

/// Structured record emitted whenever a dead/orphaned Fabrica worktree is reaped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReapedWorktree {
    pub worktree_path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    pub owner_agent: String,
    pub owner_pid: u32,
    pub owner_run_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue_number: Option<u64>,
    pub reason: WorktreeReapReason,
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

    #[test]
    fn worktree_owner_metadata_json_roundtrips_and_extracts_holder() {
        let meta = WorktreeOwnerMetadata {
            agent: "timfpark-agent-beatriz[bot]".to_string(),
            pid: 98765,
            run_id: "run-abc".to_string(),
            worktree_path: PathBuf::from(
                "/tmp/fabrica-worktrees/timfpark-agent-beatriz-bot/issue-90-1234abcd",
            ),
            branch: Some("issue/90-reap-cattle".to_string()),
            local_branch: Some("issue/90-reap-cattle--fabrica-1234abcd".to_string()),
            issue_number: Some(90),
            created_at: DateTime::parse_from_rfc3339("2026-12-12T12:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
        };
        let raw = meta.to_json().unwrap();
        let parsed = WorktreeOwnerMetadata::from_json(&raw).unwrap();
        assert_eq!(parsed, meta);
        assert_eq!(
            parsed.to_holder(),
            WorktreeHolder {
                agent_login: "timfpark-agent-beatriz[bot]".to_string(),
                run_id: "run-abc".to_string(),
                pid: 98765,
            }
        );

        // Pre-existing metadata without `local_branch` deserializes cleanly.
        let legacy_json = r#"{
            "agent": "timfpark-agent-beatriz[bot]",
            "pid": 98765,
            "run_id": "run-legacy",
            "worktree_path": "/tmp/fabrica-worktrees/timfpark-agent-beatriz-bot/issue-90-legacy",
            "branch": "issue/90-reap-cattle",
            "issue_number": 90,
            "created_at": "2026-12-12T12:00:00Z"
        }"#;
        let legacy = WorktreeOwnerMetadata::from_json(legacy_json).unwrap();
        assert_eq!(legacy.branch.as_deref(), Some("issue/90-reap-cattle"));
        assert_eq!(legacy.local_branch, None);
    }

    #[test]
    fn matches_agent_logins_and_parses_issue_branch_numbers() {
        assert!(agent_logins_match(
            "@Agent-Beatriz[bot]",
            "agent-beatriz[bot]"
        ));
        assert!(!agent_logins_match("agent-alpha[bot]", "agent-beta[bot]"));
        assert_eq!(
            parse_issue_number_from_branch("issue/90-reap-stale-worktrees"),
            Some(90)
        );
        assert_eq!(parse_issue_number_from_branch("issue/7"), Some(7));
        assert_eq!(parse_issue_number_from_branch("feat/not-an-issue"), None);
    }
}
