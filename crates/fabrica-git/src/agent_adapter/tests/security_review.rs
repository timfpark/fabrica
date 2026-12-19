use super::{GitWorkspaceAdapter, Path, WorktreeManager, git, init_repo_with_branch, tempdir};
use chrono::Utc;
use fabrica_core::config::{FabricaConfig, SecurityScopeMode};
use fabrica_core::security_review::{
    SecurityReviewRequest as Request, SecurityReviewWorkspace, WorkflowWatermark,
};
use fabrica_core::telemetry::WorkflowId;
use std::fs;

fn fixture(root: &Path) -> GitWorkspaceAdapter {
    let (_, repo) = init_repo_with_branch(root, "review", "trunk");
    let manager = WorktreeManager::new(&repo, root.join("worktrees"), &[]).unwrap();
    GitWorkspaceAdapter::new(repo, manager).with_default_branch("trunk")
}

fn commit(repo: &Path, path: &str, contents: &str) -> String {
    let file = repo.join(path);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(file, contents).unwrap();
    git(repo, &["add", "."]);
    git(repo, &["commit", "-m", "fixture"]);
    git(repo, &["rev-parse", "HEAD"])
}

fn watermark(sha: &str, cursor: u64) -> WorkflowWatermark {
    let mut mark = WorkflowWatermark::first_attempt(
        WorkflowId::security_review(),
        Utc::now(),
        "run".into(),
        "worker".into(),
    );
    mark.last_audited_sha = Some(sha.into());
    mark.subsystem_cursor = cursor;
    mark
}

#[test]
fn oldest_first_uses_cumulative_diff_and_pins_the_checkout_through_cleanup() {
    let tmp = tempdir().unwrap();
    let adapter = fixture(tmp.path());
    let repo = &adapter.repo_root;
    let base = git(repo, &["rev-parse", "HEAD"]);
    git(repo, &["switch", "-c", "side"]);
    commit(repo, "side.txt", &"s".repeat(1024));
    git(repo, &["switch", "trunk"]);
    commit(repo, "src/lib.rs", "first\n");
    let second = commit(repo, "src/lib.rs", "second\n");
    git(repo, &["merge", "--no-ff", "side", "-m", "merge fixture"]);
    let tip = git(repo, &["rev-parse", "HEAD"]);
    git(repo, &["push", "origin", "trunk"]);
    let mut config = FabricaConfig::default();
    config.security_review.subsystems = vec!["src".into(), "docs".into()];
    let expected = git(repo, &["diff", &base, &second]);
    config.prompts.budgets.security_diff_bytes = expected.len() + 1;
    let mark = watermark(&base, 1);
    let plan = adapter
        .plan_security_review(&config, Some(&mark), Request::Scheduled)
        .unwrap();
    assert_eq!(plan.unified_diff, format!("{expected}\n"));
    assert!(!plan.diff_truncated);
    assert_eq!(plan.chunk_target_sha, second);
    assert_eq!(plan.subsystems, Vec::<String>::new());
    let progress = plan.advance_on_success.as_ref().unwrap();
    assert_eq!(progress.last_audited_sha, second);
    assert_eq!(progress.subsystem_cursor, 1);

    let lease = adapter.create_security_review_worktree(&plan).unwrap();
    let path = lease.path().to_owned();
    assert_eq!(lease.base_sha(), second);
    assert_eq!(git(&path, &["branch", "--show-current"]), "");
    assert_eq!(git(&path, &["status", "--porcelain"]), "");
    assert!(!path.join("side.txt").exists());
    fs::write(path.join("untracked"), "discard").unwrap();
    drop(lease);
    assert!(!path.exists());
    assert!(!git(repo, &["worktree", "list"]).contains("security-review"));

    config.prompts.budgets.security_diff_bytes = 4096;
    let next = adapter
        .plan_security_review(&config, Some(&watermark(&second, 1)), Request::Scheduled)
        .unwrap();
    assert_eq!(next.chunk_target_sha, tip);
    assert!(next.unified_diff.contains("side.txt"));
    assert_eq!(next.subsystems, ["docs"]);
    assert_eq!(next.advance_on_success.unwrap().subsystem_cursor, 0);
}

#[test]
fn oversized_first_commit_is_utf8_bounded_and_never_skipped_after_a_revert() {
    let tmp = tempdir().unwrap();
    let adapter = fixture(tmp.path());
    let repo = &adapter.repo_root;
    let mark = watermark(&git(repo, &["rev-parse", "HEAD"]), 0);
    fs::write(repo.join("a.txt"), "x".repeat(2048)).unwrap();
    let first = commit(repo, "src/auth.rs", &"\u{20ac}".repeat(1024));
    git(repo, &["revert", "--no-edit", "HEAD"]);
    git(repo, &["push", "origin", "trunk"]);
    let mut config = FabricaConfig::default();
    config.prompts.budgets.security_diff_bytes = 257;
    let plan = adapter
        .plan_security_review(&config, Some(&mark), Request::Scheduled)
        .unwrap();
    assert_eq!(plan.chunk_target_sha, first);
    assert!(plan.diff_truncated);
    assert!(plan.unified_diff.starts_with("diff --git a/src/auth.rs"));
    assert!((255..=257).contains(&plan.unified_diff.len()));
    assert_eq!(plan.advance_on_success.unwrap().last_audited_sha, first);
}

#[test]
fn first_run_and_rewritten_or_missing_bases_sweep_the_pinned_tip() {
    let tmp = tempdir().unwrap();
    let adapter = fixture(tmp.path());
    let repo = &adapter.repo_root;
    let tip = commit(repo, "crates/lib/src/lib.rs", "tracked");
    git(repo, &["push", "origin", "trunk"]);
    let unrelated = commit(repo, "aaa/local", "not on origin");
    let mut config = FabricaConfig::default();
    config.security_review.scope_mode = SecurityScopeMode::Diff;
    let initial = adapter
        .plan_security_review(&config, None, Request::Scheduled)
        .unwrap();
    assert!(!initial.watermark_reset);
    assert!(initial.base_sha.is_none() && initial.unified_diff.is_empty());
    assert_eq!(initial.subsystems, [".fabrica"]);
    assert_eq!(initial.advance_on_success.unwrap().last_audited_sha, tip);

    for sha in [unrelated, "f".repeat(40)] {
        let mark = watermark(&sha, 1);
        let reset = adapter
            .plan_security_review(&config, Some(&mark), Request::Scheduled)
            .unwrap();
        assert!(reset.watermark_reset);
        assert!(reset.base_sha.is_none() && reset.unified_diff.is_empty());
        assert_eq!(reset.chunk_target_sha, tip);
        assert_eq!(reset.subsystems, ["crates/lib"]);
        assert_eq!(reset.advance_on_success.unwrap().subsystem_cursor, 0);
        assert!(
            adapter
                .plan_security_review(&config, None, Request::Diff { since: Some(&sha) })
                .is_err()
        );
    }
    let full = adapter
        .plan_security_review(&config, None, Request::Full)
        .unwrap();
    assert_eq!(full.subsystems, [".fabrica", "crates/lib"]);
    assert!(full.advance_on_success.is_none());
}

#[test]
fn rotation_wraps_and_explicit_requests_never_offer_a_watermark_update() {
    let tmp = tempdir().unwrap();
    let adapter = fixture(tmp.path());
    let repo = &adapter.repo_root;
    let base = git(repo, &["rev-parse", "HEAD"]);
    let tip = commit(repo, "src/lib.rs", "new");
    git(repo, &["push", "origin", "trunk"]);
    let mark = watermark(&tip, u64::MAX);
    let mut config = FabricaConfig::default();
    config.security_review.scope_mode = SecurityScopeMode::Subsystem;
    config.security_review.subsystems = vec!["src".into(), ".fabrica".into()];
    let plan = adapter
        .plan_security_review(&config, Some(&mark), Request::Scheduled)
        .unwrap();
    assert_eq!(plan.subsystems, [".fabrica"]);
    assert_eq!(plan.advance_on_success.unwrap().subsystem_cursor, 0);
    for request in [
        Request::Subsystem,
        Request::Full,
        Request::Diff { since: None },
        Request::Diff { since: Some(&base) },
    ] {
        let plan = adapter
            .plan_security_review(&config, Some(&mark), request)
            .unwrap();
        assert!(plan.advance_on_success.is_none());
        match request {
            Request::Full => assert_eq!(plan.subsystems, ["src", ".fabrica"]),
            Request::Diff { since: Some(_) } => assert!(plan.unified_diff.contains("+new")),
            Request::Diff { since: None } => assert_eq!(plan.unified_diff, ""),
            Request::Subsystem => assert_eq!(plan.subsystems, [".fabrica"]),
            Request::Scheduled => unreachable!(),
        }
    }
}

#[test]
fn lockfile_payloads_do_not_consume_the_budget_or_prevent_catch_up() {
    let tmp = tempdir().unwrap();
    let adapter = fixture(tmp.path());
    let repo = &adapter.repo_root;
    let mark = watermark(&git(repo, &["rev-parse", "HEAD"]), 0);
    commit(repo, "web/package-lock.json", &"x".repeat(4096));
    let tip = commit(repo, "web/app.js", "small\n");
    git(repo, &["push", "origin", "trunk"]);
    let mut config = FabricaConfig::default();
    config.prompts.budgets.security_diff_bytes = 512;
    let plan = adapter
        .plan_security_review(&config, Some(&mark), Request::Scheduled)
        .unwrap();
    assert_eq!(plan.chunk_target_sha, tip);
    assert!(!plan.diff_truncated);
    assert!(plan.unified_diff.contains("+small"));
    assert!(!plan.unified_diff.contains("package-lock.json"));
    assert_eq!(plan.subsystems, [".fabrica"]);
}
