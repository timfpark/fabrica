use super::{GitWorkspaceAdapter, WorktreeGuardLease};
use crate::worktree::{
    WorktreeError, is_ancestor, refresh_origin_branch_with_token, run_git, run_git_bytes,
    scrubbed_git_command,
};
use fabrica_core::agent::{AgentPortError, WorktreeLease};
use fabrica_core::attempt::is_valid_sha40;
use fabrica_core::config::{FabricaConfig, SecurityScopeMode};
use fabrica_core::prompt::LOCKFILE_BASENAMES;
use fabrica_core::security_review::{
    SecurityReviewAdvance, SecurityReviewPlan, SecurityReviewRequest as Request,
    SecurityReviewWorkspace, WorkflowWatermark,
};
use fabrica_core::telemetry::WorkflowId;
use std::io::{self, Read, Write};
use std::path::Path;
use std::process::Stdio;

impl SecurityReviewWorkspace for GitWorkspaceAdapter {
    fn plan_security_review(
        &self,
        config: &FabricaConfig,
        watermark: Option<&WorkflowWatermark>,
        request: Request<'_>,
    ) -> Result<SecurityReviewPlan, AgentPortError> {
        let token = self.resolve_token()?;
        let tip =
            refresh_origin_branch_with_token(&self.repo_root, &self.default_branch, token.as_ref())
                .map_err(|e| AgentPortError::Git(e.to_string()))?;
        plan(&self.repo_root, &tip, config, watermark, request)
            .map_err(|e| AgentPortError::Git(e.to_string()))
    }

    fn create_security_review_worktree(
        &self,
        plan: &SecurityReviewPlan,
    ) -> Result<Box<dyn WorktreeLease>, AgentPortError> {
        let sha = &plan.chunk_target_sha;
        if !is_valid_sha40(sha) {
            return Err(AgentPortError::Git(
                "expected a full review target SHA".into(),
            ));
        }
        let guard = self
            .worktree_manager
            .create_detached_at_commit(sha, "security-review")
            .map_err(|e| AgentPortError::Git(e.to_string()))?;
        guard
            .verify_clean_and_at_sha(sha)
            .map_err(|e| AgentPortError::Git(e.to_string()))?;
        Ok(Box::new(WorktreeGuardLease(guard)))
    }
}

fn plan(
    repo: &Path,
    tip: &str,
    config: &FabricaConfig,
    watermark: Option<&WorkflowWatermark>,
    request: Request<'_>,
) -> Result<SecurityReviewPlan, WorktreeError> {
    let review = &config.security_review;
    let (mode, since) = match request {
        Request::Scheduled => (review.scope_mode, None),
        Request::Diff { since } => (SecurityScopeMode::Diff, since),
        Request::Subsystem | Request::Full => (SecurityScopeMode::Subsystem, None),
    };
    if watermark.is_some_and(|mark| mark.workflow != WorkflowId::security_review()) {
        return Err(WorktreeError::InvariantViolation(
            "expected a security_review watermark".into(),
        ));
    }
    let previous = watermark.filter(|mark| mark.last_audited_sha.is_some());
    let mut cursor = previous.map_or(0, |mark| mark.subsystem_cursor);
    let mut result = SecurityReviewPlan {
        base_sha: None,
        chunk_target_sha: tip.into(),
        unified_diff: String::new(),
        diff_truncated: false,
        subsystems: Vec::new(),
        watermark_reset: false,
        advance_on_success: None,
    };
    if matches!(request, Request::Scheduled | Request::Diff { .. })
        && let Some(base) =
            since.or_else(|| previous.and_then(|mark| mark.last_audited_sha.as_deref()))
    {
        if !reachable(repo, base, tip)? {
            if since.is_some() {
                return Err(WorktreeError::InvariantViolation(
                    "--since must be an ancestor of the default branch".into(),
                ));
            }
            result.watermark_reset = true;
        } else if mode != SecurityScopeMode::Subsystem {
            result.base_sha = Some(base.into());
            oldest_chunk(
                repo,
                base,
                tip,
                config.prompts.budgets.security_diff_bytes,
                &mut result,
            )?;
        }
    }
    if result.base_sha.is_none()
        || (mode == SecurityScopeMode::Hybrid && result.chunk_target_sha == tip)
    {
        let subsystems = if review.subsystems.is_empty() {
            discover_subsystems(repo, tip)?
        } else {
            review.subsystems.clone()
        };
        if request == Request::Full {
            result.subsystems = subsystems;
        } else {
            let (selected, next) = rotate(&subsystems, cursor);
            result.subsystems.push(selected.to_owned());
            cursor = next;
        }
    }
    if request == Request::Scheduled {
        result.advance_on_success = Some(SecurityReviewAdvance {
            last_audited_sha: result.chunk_target_sha.clone(),
            subsystem_cursor: cursor,
        });
    }
    Ok(result)
}

fn rotate(subsystems: &[String], cursor: u64) -> (&str, u64) {
    let count = subsystems.len() as u64;
    let index = cursor % count;
    (
        &subsystems[usize::try_from(index).expect("bounded index")],
        (index + 1) % count,
    )
}

fn reachable(repo: &Path, base: &str, tip: &str) -> Result<bool, WorktreeError> {
    if !is_valid_sha40(base) {
        return Err(WorktreeError::InvariantViolation(
            "expected a full review base SHA".into(),
        ));
    }
    let args = [
        "rev-parse",
        "--verify",
        "--quiet",
        &format!("{base}^{{commit}}"),
    ];
    let output = scrubbed_git_command(repo).args(args).output()?;
    match output.status.code() {
        Some(0) => is_ancestor(repo, base, tip),
        Some(1) => Ok(false),
        _ => Err(WorktreeError::GitCommand {
            args: args.into_iter().map(str::to_owned).collect(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }),
    }
}

fn discover_subsystems(repo: &Path, tip: &str) -> Result<Vec<String>, WorktreeError> {
    let directories = |tree: &str| {
        let bytes = run_git_bytes(repo, &["ls-tree", "-d", "-z", "--name-only", tree], None)?;
        String::from_utf8(bytes)
            .map_err(|_| WorktreeError::InvariantViolation("non-UTF-8 subsystem directory".into()))
    };
    let mut paths = Vec::new();
    for dir in directories(tip)?.split_terminator('\0') {
        if dir == "crates" {
            let crates = directories(&format!("{tip}:crates"))?;
            if !crates.is_empty() {
                paths.extend(
                    crates
                        .split_terminator('\0')
                        .map(|name| format!("crates/{name}")),
                );
                continue;
            }
        }
        paths.push(dir.to_owned());
    }
    paths.sort();
    if paths.is_empty() {
        paths.push(".".into());
    }
    Ok(paths)
}

fn oldest_chunk(
    repo: &Path,
    base: &str,
    tip: &str,
    budget: usize,
    plan: &mut SecurityReviewPlan,
) -> Result<(), WorktreeError> {
    if budget == 0 {
        return Err(WorktreeError::InvariantViolation(
            "security_diff_bytes must be positive".into(),
        ));
    }
    if base == tip {
        return Ok(());
    }
    let commits = run_git(
        repo,
        &[
            "rev-list",
            "--first-parent",
            "--reverse",
            &format!("{base}..{tip}"),
        ],
    )?;
    if commits.lines().next_back() != Some(tip) {
        return Err(WorktreeError::InvariantViolation(
            "incomplete first-parent review range".into(),
        ));
    }
    // Git's order file puts relevant source ahead of bulk data even when the
    // first commit alone exceeds the budget. Within each group Git sorts paths.
    let mut order = tempfile::NamedTempFile::new()?;
    order.write_all(b"*auth*\n*security*\n*permission*\n*crypto*\n*token*\n*/src/*\nsrc/*\n*.rs\n*.py\n*.go\n*.js\n*.ts\n")?;
    for (i, sha) in commits.lines().enumerate() {
        // Always compare against the original base: adjacent patches can
        // overlap, and a later revert must not hide an overflowing prefix.
        let mut diff = bounded_diff(repo, base, sha, budget, order.path())?;
        if diff.len() > budget {
            if i != 0 {
                break;
            }
            diff.truncate(diff.floor_char_boundary(budget));
            plan.diff_truncated = true;
        }
        sha.clone_into(&mut plan.chunk_target_sha);
        plan.unified_diff = diff;
        if plan.diff_truncated {
            break;
        }
    }
    Ok(())
}

fn bounded_diff(
    repo: &Path,
    base: &str,
    sha: &str,
    budget: usize,
    order: &Path,
) -> Result<String, WorktreeError> {
    let mut child = scrubbed_git_command(repo)
        .args([
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--no-renames",
            "--ignore-submodules=none",
            "--unified=3",
            "-O",
        ])
        .arg(order)
        .args([base, sha, "--"])
        .args(
            LOCKFILE_BASENAMES
                .iter()
                .map(|name| format!(":(exclude,glob)**/{name}")),
        )
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    // Keep only the prefix and one overflow byte, but drain and check Git
    // before accepting the chunk, even if a single file is very large.
    let mut stdout = child.stdout.take().expect("piped Git stdout");
    let mut bytes = Vec::new();
    let read = stdout
        .by_ref()
        .take(budget.saturating_add(1) as u64)
        .read_to_end(&mut bytes)
        .and_then(|_| io::copy(&mut stdout, &mut io::sink()));
    drop(stdout);
    let status = child.wait()?;
    read?;
    if !status.success() {
        return Err(WorktreeError::GitCommand {
            args: vec!["diff".into(), base.into(), sha.into()],
            stderr: status.to_string(),
        });
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

#[cfg(test)]
mod tests {
    use super::rotate;

    #[test]
    fn rotation_respects_configured_order_even_after_the_list_shrinks() {
        let paths = ["web".into(), "api".into(), "cli".into()];
        assert_eq!(rotate(&paths, 4), ("api", 2));
        assert_eq!(rotate(&paths, 5), ("cli", 0));
        assert_eq!(rotate(&paths[..1], u64::MAX), ("web", 0));
    }
}
