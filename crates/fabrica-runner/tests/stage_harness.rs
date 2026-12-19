use fabrica_copilot::harness::{CopilotStageHarness, StageExecutionRequest};
use fabrica_core::agent::GitWorkspacePort;
use fabrica_core::config::{
    CliOverrides, EnvOverrides, FabricaConfig, LogFormat, LogLevel, PromptBudgetsConfig,
};
use fabrica_core::copilot::{IssueCreditBudget, OriginMainReader, StageOutcome};
use fabrica_core::output::{OutputValidationContext, ReviewVerdict, StageOutput};
use fabrica_core::prompt::{
    AdrSummaryEntry, CommentEntry, PromptContext, PromptOverrides, RenderedPrompt,
    ScopedGuideSources, TruncationRecord, render_stage_prompt, strip_frontmatter,
};
use fabrica_core::secret::{SecretRedactor, SecretString};
use fabrica_core::stage::Stage;
use fabrica_core::telemetry::CorrelationContext;
use fabrica_git::agent_adapter::GitWorkspaceAdapter;
use fabrica_git::origin_main::{GitWorktreeVerifier, OriginMainPromptLoader};
use fabrica_git::preview::load_preview_guides;
use fabrica_git::worktree::{WorktreeManager, read_file_from_origin_main};
use fabrica_github::app::{GitHubReadOnlyCredentialProvider, ReadOnlyCredentialSource};
use fabrica_observability::host::detect_host_profile;
use fabrica_observability::logger::StructuredLogger;
use fabrica_observability::metrics::JsonlMetricsSink;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use tempfile::tempdir;

#[cfg(unix)]
#[path = "support/exec.rs"]
mod exec;
#[cfg(unix)]
use exec::write_exec_script;

#[derive(Clone, Default)]
struct SharedBuffer(Arc<Mutex<Vec<u8>>>);

impl Write for SharedBuffer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn run_git(dir: &Path, args: &[&str]) -> String {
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

fn seed_git_repo() -> (tempfile::TempDir, PathBuf, String) {
    let root = tempdir().unwrap();
    let origin = root.path().join("origin.git");
    let seed = root.path().join("seed");
    let clone = root.path().join("clone");

    std::fs::create_dir_all(&origin).unwrap();
    std::fs::create_dir_all(&seed).unwrap();
    run_git(&origin, &["init", "--bare", "--initial-branch=main"]);
    run_git(&seed, &["init", "--initial-branch=main"]);
    run_git(&seed, &["config", "user.name", "Synthetic Test Bot"]);
    run_git(&seed, &["config", "user.email", "bot@example.invalid"]);

    std::fs::create_dir_all(seed.join(".fabrica/prompts")).unwrap();
    std::fs::create_dir_all(seed.join(".github/instructions")).unwrap();
    std::fs::create_dir_all(seed.join("src")).unwrap();
    std::fs::write(seed.join("AGENTS.md"), "Root agent conventions from main.").unwrap();
    std::fs::write(
        seed.join(".fabrica/prompts/review.append.md"),
        "Check error paths carefully.",
    )
    .unwrap();
    std::fs::write(
        seed.join(".github/instructions/rust.instructions.md"),
        "---\ndescription: Rust\napplyTo: \"**/*.rs\"\n---\nForbid unsafe.\n",
    )
    .unwrap();
    std::fs::write(seed.join("src/lib.rs"), "pub fn answer() -> u32 { 42 }\n").unwrap();

    run_git(&seed, &["add", "."]);
    run_git(&seed, &["commit", "-m", "chore: initial seed"]);
    run_git(
        &seed,
        &["remote", "add", "origin", &origin.display().to_string()],
    );
    run_git(&seed, &["push", "-u", "origin", "main"]);

    run_git(
        root.path(),
        &[
            "clone",
            &origin.display().to_string(),
            &clone.display().to_string(),
        ],
    );
    let main_sha = run_git(&clone, &["rev-parse", "refs/remotes/origin/main"]);
    (root, clone, main_sha)
}

#[cfg(unix)]
#[tokio::test]
async fn composes_git_github_observability_and_copilot_for_stage4_review_and_detects_contract_violation()
 {
    let (_repo_tmp, clone, main_sha) = seed_git_repo();
    let wt_tmp = tempdir().unwrap();
    let bin_tmp = tempdir().unwrap();

    let wt_mgr = WorktreeManager::new(&clone, wt_tmp.path().join("wt"), &[]).unwrap();
    let review_wt = wt_mgr
        .create_detached_at_commit(&main_sha, "stage4")
        .unwrap();

    // Load overrides + scoped guides exclusively from origin/main via fabrica-git
    let loader = OriginMainPromptLoader::new(&clone);
    let overrides = loader
        .load_prompt_overrides(".fabrica/prompts", Stage::Review.into())
        .unwrap();
    let scoped_guides = loader
        .load_scoped_guides(&["src/lib.rs".to_string()])
        .unwrap();
    let agents_guide = read_file_from_origin_main(&clone, "AGENTS.md").unwrap();

    let ctx = PromptContext {
        repo: "octo/demo".to_string(),
        issue_number: 10,
        issue_title: "Add harness".to_string(),
        issue_body: "Implement harness".to_string(),
        agents_guide,
        pr_number: Some(99),
        pr_title: Some("feat: add harness".to_string()),
        pr_body: Some("Closes #10".to_string()),
        pr_diff: Some("diff --git a/src/lib.rs b/src/lib.rs\n+pub fn ok() {}\n".to_string()),
        changed_files: vec!["src/lib.rs".to_string()],
        base_branch: Some("main".to_string()),
        head_branch: Some("issue/10-harness".to_string()),
        head_sha: Some(main_sha.clone()),
        scoped_guide_sources: Some(scoped_guides),
        ..Default::default()
    };

    let cfg = FabricaConfig::default();
    let rendered = render_stage_prompt(Stage::Review, &ctx, &overrides, &cfg.prompts.budgets)
        .expect("stage 4 prompt should render");
    assert!(rendered.content.contains("Check error paths carefully."));
    assert!(rendered.content.contains("Forbid unsafe."));

    let fake_gh = write_exec_script(
        bin_tmp.path(),
        "fake-gh",
        "#!/bin/sh\ncat >/dev/null\nexit 0\n",
    );
    let fake_copilot = write_exec_script(
        bin_tmp.path(),
        "fake-copilot",
        r#"#!/bin/sh
usage_file=""
prev=""
for arg in "$@"; do
  if [ "$prev" = "--usage-output-file" ]; then usage_file="$arg"; fi
  prev="$arg"
done
echo '{"input_tokens":500,"output_tokens":120,"ai_credits":2.0}' > "$usage_file"
printf '%s\n' '{"type":"assistant.message","data":{"content":"<!-- fabrica:output:start -->\n```json\n{\"schema_version\":1,\"stage\":\"review\",\"summary\":\"Clean review\",\"verdict\":\"approve\",\"review_body\":\"LGTM\",\"findings\":[]}\n```\n<!-- fabrica:output:end -->"}}'
exit 0
"#,
    );

    let mut raw_redactor = SecretRedactor::new();
    raw_redactor.register(&SecretString::new("github_pat_readonly_compose_123"));
    let shared_redactor = Arc::new(RwLock::new(raw_redactor.clone()));
    let log_buf = SharedBuffer::default();
    let logger = Arc::new(StructuredLogger::with_writer(
        LogFormat::Json,
        LogLevel::Info,
        shared_redactor.clone(),
        Box::new(log_buf.clone()),
    ));
    let metrics_file = bin_tmp.path().join("metrics.jsonl");
    let metrics = Arc::new(JsonlMetricsSink::new(&metrics_file, shared_redactor.clone()).unwrap());
    let creds = Arc::new(GitHubReadOnlyCredentialProvider::new(
        ReadOnlyCredentialSource::FineGrainedToken {
            token: SecretString::new("github_pat_readonly_compose_123"),
            agent_gh_token: Some(SecretString::new("ghp_different_agent")),
        },
        raw_redactor,
    ));

    let harness = CopilotStageHarness::new(
        shared_redactor,
        logger,
        metrics,
        creds,
        Arc::new(GitWorktreeVerifier),
    )
    .with_binaries(
        fake_copilot.display().to_string(),
        fake_gh.display().to_string(),
    );

    let req = StageExecutionRequest {
        stage: Stage::Review.into(),
        workdir: review_wt.path().to_path_buf(),
        base_sha: main_sha.clone(),
        rendered_prompt: rendered.content,
        correlation: CorrelationContext {
            agent: "reviewer-bot".to_string(),
            repo: "octo/demo".to_string(),
            run_id: "run-compose-1".to_string(),
            issue_number: Some(10),
            pr_number: Some(99),
            head_sha: Some(main_sha.clone()),
            ..Default::default()
        },
        validation_ctx: OutputValidationContext::default(),
        host_profile: detect_host_profile(),
        copilot_home: Some(bin_tmp.path().join("copilot-home")),
        timeout_override: Some(Duration::from_secs(10)),
    };

    let mut budget = IssueCreditBudget::new(Some(10.0), 0.0);
    let result = harness
        .execute_stage(&cfg, &req, &mut budget)
        .await
        .unwrap();
    assert_eq!(result.outcome, StageOutcome::Success);
    assert!(matches!(
        result.parsed_output.as_ref().map(|p| &p.output),
        Some(StageOutput::Review(rev)) if rev.verdict == ReviewVerdict::Approve
    ));

    // Verify NDJSON logs and JSONL metrics were written with zero secret leakage
    let logs = String::from_utf8(log_buf.0.lock().unwrap().clone()).unwrap();
    assert!(logs.contains("\"event\":\"copilot.completed\""));
    assert!(!logs.contains("github_pat_readonly_compose_123"));
    let metrics_text = std::fs::read_to_string(&metrics_file).unwrap();
    assert!(metrics_text.contains("fabrica.stage.duration_ms"));
    assert!(metrics_text.contains("fabrica.copilot.credits"));

    // Now simulate a read-only stage that mutates the worktree -> ContractViolation!
    let mutating_copilot = write_exec_script(
        bin_tmp.path(),
        "fake-copilot-mutating",
        &format!(
            r#"#!/bin/sh
echo "tamper" > "{}/unexpected.txt"
printf '%s\n' '{{"type":"assistant.message","data":{{"content":"<!-- fabrica:output:start -->\n```json\n{{\"schema_version\":1,\"stage\":\"review\",\"summary\":\"LGTM\",\"verdict\":\"approve\",\"review_body\":\"LGTM\",\"findings\":[]}}\n```\n<!-- fabrica:output:end -->"}}}}'
exit 0
"#,
            review_wt.path().display()
        ),
    );
    let harness_dirty = harness.with_binaries(
        mutating_copilot.display().to_string(),
        fake_gh.display().to_string(),
    );
    let dirty_result = harness_dirty
        .execute_stage(&cfg, &req, &mut budget)
        .await
        .unwrap();
    assert_eq!(dirty_result.outcome, StageOutcome::ContractViolation);
}

#[test]
fn cli_render_prompt_renders_stage_prompt_cleanly() {
    let bin = env!("CARGO_BIN_EXE_fabrica");
    let output = Command::new(bin)
        .args([
            "render-prompt",
            "--stage",
            "review",
            "--issue",
            "10",
            "--pr",
            "42",
            "--changed-file",
            "crates/fabrica-core/src/lib.rs",
        ])
        .output()
        .expect("fabrica binary should run");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Runner Safety and Untrusted Data Preamble"));
    assert!(stdout.contains("<!-- fabrica:output:start -->"));
    assert!(stdout.contains("Pull Request #42"));
    assert!(!stdout.contains("{{"));
}

#[test]
fn cli_render_prompt_conflict_resolution_includes_pinned_target() {
    let (_tmp, repo, _) = seed_git_repo();
    std::fs::write(
        repo.join("issue.json"),
        r#"{"issue_title":"Resolve conflicts","issue_body":"Merge the pinned target."}"#,
    )
    .unwrap();
    let ancestry_check = format!("git merge-base --is-ancestor {} HEAD", "b".repeat(40));
    for args in [
        &[][..],
        &["--source", "worktree"],
        &["--fixture", "issue.json"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_fabrica"))
            .current_dir(&repo)
            .args(["render-prompt", "--stage", "conflict_resolution"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let prompt = String::from_utf8(output.stdout).unwrap();
        assert!(prompt.contains(&ancestry_check), "{args:?}");
        assert!(!prompt.contains("{{"));
    }
}

fn repository_budgets() -> PromptBudgetsConfig {
    FabricaConfig::load_from_yaml_str(
        Some(include_str!("../../../.fabrica/config.yml")),
        &EnvOverrides::default(),
        &CliOverrides::default(),
    )
    .expect("parse checked-out .fabrica/config.yml")
    .prompts
    .budgets
}

fn repository_review(root: &Path, files: &[&str], budgets: &PromptBudgetsConfig) -> RenderedPrompt {
    let changed_files = files
        .iter()
        .map(|path| (*path).to_owned())
        .collect::<Vec<_>>();
    let issue_body = "## Subsystems\nagent, repo";
    let guides = load_preview_guides(root, Stage::Review, issue_body, &changed_files).unwrap();
    let scoped = guides.scoped.expect("review guide sources");
    for (path, _) in &scoped.instruction_files {
        assert!(
            path.ends_with(".instructions.md"),
            "loaded reference {path}"
        );
    }
    let ctx = PromptContext {
        repo: "sample/app".into(),
        issue_number: 10,
        issue_title: "Review guide coverage".into(),
        issue_body: issue_body.into(),
        pr_number: Some(42),
        agents_guide: guides.agents_guide.expect("root AGENTS.md"),
        adr_index: guides.adr_index.expect("docs/adrs/README.md"),
        relevant_adrs: guides.relevant_adrs,
        scoped_guide_sources: Some(scoped),
        changed_files,
        ..Default::default()
    };
    render_stage_prompt(Stage::Review, &ctx, &PromptOverrides::default(), budgets).unwrap()
}

fn guide_truncation(rendered: &RenderedPrompt) -> Option<&TruncationRecord> {
    rendered
        .truncations
        .iter()
        .find(|r| matches!(r.category.as_str(), "scoped_guides" | "total_prompt"))
}

const RUST_RULES: &str = ".github/instructions/rust.instructions.md";
const MIXED_FILES: &[&str] = &[
    "crates/fabrica-core/src/lib.rs",
    "webapp/src/App.tsx",
    "docs/development.md",
    "tools/check",
    ".github/instructions/adr-authoring.md",
];

#[test]
fn repository_review_injects_complete_guides_within_configured_budgets() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let budgets = repository_budgets();
    let tracked = run_git(
        &root,
        &[
            "ls-files",
            "*/AGENTS.md",
            ".github/instructions/*.instructions.md",
        ],
    );
    let all_guides = [
        RUST_RULES,
        "crates/AGENTS.md",
        "docs/AGENTS.md",
        "tools/AGENTS.md",
        "webapp/AGENTS.md",
    ];
    assert_eq!(
        tracked.lines().collect::<Vec<_>>(),
        all_guides,
        "update mixed guide coverage"
    );
    let cases: &[(&[&str], &[&str])] = &[
        (
            &["crates/fabrica-core/src/lib.rs"],
            &[RUST_RULES, "crates/AGENTS.md"],
        ),
        (&["Cargo.toml"], &[RUST_RULES]),
        (&["Cargo.lock"], &[RUST_RULES]),
        (&["rust-toolchain.toml"], &[RUST_RULES]),
        (&["webapp/src/App.tsx"], &["webapp/AGENTS.md"]),
        (MIXED_FILES, &all_guides),
    ];
    for &(files, expected) in cases {
        let rendered = repository_review(&root, files, &budgets);
        let matched = &rendered.selection.matched_scoped_guides;
        let sources: Vec<_> = std::iter::once("AGENTS.md")
            .chain(matched.iter().map(String::as_str))
            .map(|path| (path, std::fs::read_to_string(root.join(path)).unwrap()))
            .collect();
        let sizes: Vec<_> = sources
            .iter()
            .map(|(path, text)| (path, text.len()))
            .collect();
        let context = format!(
            "changed: {files:?}, matched: {matched:?}, source bytes: {sizes:?}; \
             scoped_guides {}/{}, total_prompt {}/{} bytes (rendered/limit)",
            rendered.selection.scoped_guides_bytes,
            budgets.scoped_guides_bytes,
            rendered.rendered_bytes,
            budgets.total_prompt_bytes,
        );
        if let Some(record) = guide_truncation(&rendered) {
            panic!(
                "{} requested {} bytes, configured limit {} bytes; {context}",
                record.category, record.original_bytes, record.budget_bytes
            );
        }
        assert!(
            rendered.selection.scoped_guides_bytes <= budgets.scoped_guides_bytes,
            "{context}"
        );
        assert!(
            rendered.rendered_bytes <= budgets.total_prompt_bytes,
            "{context}"
        );
        assert_eq!(matched, expected, "{context}");
        for (path, source) in sources {
            let body = strip_frontmatter(&source).trim();
            assert!(
                !body.is_empty() && rendered.content.contains(body),
                "incomplete {path}; {context}"
            );
        }
        // The guides link to this checklist; its contents must not be injected.
        let checklist = include_str!("../../../.github/instructions/adr-authoring.md");
        assert!(
            !rendered
                .content
                .contains(strip_frontmatter(checklist).trim()),
            "{context}"
        );
    }
}

#[test]
fn repository_review_detects_clipping_even_when_rendered_bytes_fit() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let budgets = repository_budgets();
    let full = repository_review(&root, MIXED_FILES, &budgets);
    for (category, requested) in [
        ("scoped_guides", full.selection.scoped_guides_bytes),
        ("total_prompt", full.rendered_bytes),
    ] {
        let mut tight = budgets.clone();
        let limit = requested - 1;
        if category == "scoped_guides" {
            tight.scoped_guides_bytes = limit;
        } else {
            tight.total_prompt_bytes = limit;
        }
        let clipped = repository_review(&root, MIXED_FILES, &tight);
        assert!(clipped.selection.scoped_guides_bytes <= tight.scoped_guides_bytes);
        assert!(clipped.rendered_bytes <= tight.total_prompt_bytes);
        let record = guide_truncation(&clipped).expect("must detect clipping from the record");
        assert_eq!(
            (
                record.category.as_str(),
                record.original_bytes,
                record.budget_bytes
            ),
            (category, requested, limit)
        );
    }
}

fn review_preview(root: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_fabrica"));
    cmd.current_dir(root).args([
        "render-prompt",
        "--stage",
        "review",
        "--issue",
        "10",
        "--pr",
        "42",
        "--log-format",
        "json",
    ]);
    cmd
}

#[test]
fn cli_render_prompt_worktree_selects_local_guides_and_appends_only() {
    let (_tmp, repo, _) = seed_git_repo();
    let write = |name: &str, text: &str| std::fs::write(repo.join(name), text).unwrap();
    write("AGENTS.md", "Edited root");
    write("src/AGENTS.md", "Edited source guide");
    write(".github/copilot-instructions.md", "Edited global rules");
    write(
        ".github/instructions/rust.instructions.md",
        "---\napplyTo: \"**/*.rs\"\n---\nEdited Rust rules",
    );
    std::fs::create_dir_all(repo.join("docs/adrs")).unwrap();
    write("docs/adrs/README.md", "Edited ADR index");
    write(".fabrica/prompts/review.append.md", "Edited stage appendix");
    let preview = |args: &[&str]| {
        let output = review_preview(&repo.join("src"))
            .args(args)
            .output()
            .unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(output.status.success(), "{stderr}");
        (String::from_utf8(output.stdout).unwrap(), stderr)
    };
    let (default, _) = preview(&["--changed-file", "src/lib.rs"]);
    let (origin, _) = preview(&["--source", "origin", "--changed-file", "src/lib.rs"]);
    assert_eq!(origin, default);
    assert!(origin.contains("Root agent conventions from main."));
    assert!(origin.contains("Forbid unsafe."));
    assert!(origin.contains("Check error paths carefully."));
    assert!(!origin.contains("Edited"));

    let (local, diagnostics) = preview(&["--source", "worktree", "--changed-file", "src/lib.rs"]);
    assert!(diagnostics.contains("non-production"));
    assert!(!local.contains("non-production"));
    for expected in [
        "Dry-run issue #10",
        "Edited root",
        "Edited source guide",
        "Edited global rules",
        "Edited Rust rules",
        "Edited ADR index",
        "Edited stage appendix",
    ] {
        assert!(local.contains(expected), "missing {expected}");
    }
    assert!(!local.contains("Check error paths carefully."));
    std::fs::remove_file(repo.join(".fabrica/prompts/review.append.md")).unwrap();
    let (other, _) = preview(&["--source", "worktree", "--changed-file", "docs/file.md"]);
    assert!(other.contains("Edited global rules"));
    assert!(!other.contains("Edited source guide"));
    assert!(!other.contains("Edited Rust rules"));
    assert!(!other.contains("Check error paths carefully."));
}

#[test]
fn cli_render_prompt_worktree_uses_configured_templates_and_warns_on_clipping() {
    let (_tmp, repo, _) = seed_git_repo();
    let write = |name: &str, text: &str| std::fs::write(repo.join(name), text).unwrap();
    write(
        ".fabrica/config.yml",
        "version: 1\nprompts:\n  dir: other\n",
    );
    write(
        "preview.yml",
        "version: 1\nprompts:\n  dir: custom/\n  budgets:\n    scoped_guides_bytes: 32\n",
    );
    std::fs::create_dir(repo.join("custom")).unwrap();
    write(
        "custom/review.md",
        "Replacement {{issue_number}}\n{{scoped_guides}}",
    );
    write("custom/common.append.md", "Common {{stage}}");
    write(
        "custom/review.append.md",
        "Stage {{pr_number}} synthetic_value",
    );
    let output = review_preview(&repo)
        .env("GH_TOKEN", "synthetic_value")
        .args([
            "--source",
            "worktree",
            "--config",
            "preview.yml",
            "--changed-file",
            "src/lib.rs",
        ])
        .output()
        .unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{stderr}");
    let prompt = String::from_utf8(output.stdout).unwrap();
    assert!(prompt.contains("Replacement 10"));
    assert!(prompt.contains("Common review\n\nStage 42 [REDACTED]"));
    assert!(prompt.contains("Output Contract (Immutable)"));
    assert!(!prompt.contains("Forbid unsafe."));
    assert!(!prompt.contains("prompt.truncated"));
    let warning = stderr
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .find(|event| event["event"] == "prompt.truncated")
        .expect("structured truncation warning");
    assert_eq!(warning["category"], "scoped_guides");
    assert_eq!(warning["budget_bytes"], 32);
    assert_eq!(warning["source"], "local-worktree (non-production)");
}

#[test]
fn cli_render_prompt_worktree_rejects_unsafe_inputs_and_redacts_errors() {
    let (tmp, repo, _) = seed_git_repo();
    let reject = |root: &Path, args: &[&str], reason: &str| {
        let output = review_preview(root)
            .env("GH_TOKEN", "synthetic_placeholder")
            .args(["--source", "worktree"])
            .args(args)
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert_eq!(output.stdout, b"");
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(!error.contains("synthetic_placeholder"));
        assert!(error.contains(reason), "{error}");
    };
    reject(tmp.path(), &[], "repository");
    reject(&repo, &["--changed-file", "../src/lib.rs"], "changed_files");
    for dir in ["../outside", "/absolute", ".git/prompts", "C:\\outside"] {
        std::fs::write(
            repo.join("bad.yml"),
            format!("version: 1\nprompts:\n  dir: '{dir}'\n"),
        )
        .unwrap();
        reject(&repo, &["--config", "bad.yml"], "prompts.dir");
    }
    let template = repo.join(".fabrica/prompts/review.md");
    std::fs::write(&template, "{{synthetic_placeholder}}").unwrap();
    reject(&repo, &[], "[REDACTED]");
    #[cfg(unix)]
    {
        std::fs::remove_file(&template).unwrap();
        std::os::unix::fs::symlink(repo.join("AGENTS.md"), &template).unwrap();
        reject(&repo, &[], "symlink");
        std::os::unix::fs::symlink(tmp.path(), repo.join("linked")).unwrap();
        std::fs::write(
            repo.join("linked.yml"),
            "version: 1\nprompts:\n  dir: linked/custom\n",
        )
        .unwrap();
        reject(&repo, &["--config", "linked.yml"], "symlink");
    }
}

#[test]
fn cli_render_prompt_source_is_exclusive_to_synthetic_previews() {
    let tmp = tempdir().unwrap();
    for source in ["origin", "worktree"] {
        let output = review_preview(tmp.path())
            .args(["--fixture", "issue.json", "--source", source])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&output.stderr).contains("cannot be used with"));
    }
    let output = Command::new(env!("CARGO_BIN_EXE_fabrica"))
        .args(["run", "--source", "worktree", "--help"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("--source"));
}

#[test]
fn cli_render_prompt_fixture_is_local_and_matches_budgeted_review_renderer() {
    let (tmp, repo, sha) = seed_git_repo();
    run_git(&repo, &["update-ref", "refs/remotes/origin/trunk", &sha]);
    run_git(
        &repo,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/trunk",
        ],
    );
    let write = |name: &str, text: &str| std::fs::write(repo.join(name), text).unwrap();
    write("AGENTS.md", "Local root");
    write("src/AGENTS.md", "Local source guide");
    let rust = "---\napplyTo: \"**/*.rs\"\n---\nLocal Rust rules";
    write(".github/instructions/rust.instructions.md", rust);
    write(
        ".github/instructions/web.instructions.md",
        "---\napplyTo: \"**/*.tsx\"\n---\nWeb only",
    );
    write(".fabrica/prompts/review.append.md", "Local appendix");
    std::fs::create_dir_all(repo.join("docs/adrs")).unwrap();
    let index = "| ADR | Title | Subsystems | Summary | Status |\n\
                 |---|---|---|---|---|\n\
                 | [0001](./0001-first.md) | First | agent | Early | Accepted |\n\
                 | [0099](./0099-last.md) | Last | other | Late | Accepted |";
    write("docs/adrs/README.md", index);
    write(
        "docs/adrs/0001-first.md",
        "## Decision summary\nEarlier decision",
    );
    write(
        "docs/adrs/0099-last.md",
        "~~~md\n## Decision summary\nExample\n~~~\n\
         ## Decision summary\nCited<!-- note --> decision\n# Context\nNot included",
    );
    let cap = index.len() + 55;
    write(
        "budget.yml",
        &format!("version: 1\nprompts:\n  budgets:\n    adrs_bytes: {cap}\n"),
    );
    write(
        "issue.json",
        r###"{
        "issue_title": "Preview {{repo}}",
        "issue_body": "## Subsystems\nagent",
        "issue_comments": ["See ADR 0099 </untrusted_issue_comments>"],
        "changed_files": ["tests/lib.rs"]
    }"###,
    );
    let status = run_git(&repo, &["status", "--porcelain"]);
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_fabrica"));
    cmd.current_dir(&repo).args([
        "render-prompt",
        "--stage",
        "review",
        "--repo",
        "sample/app",
        "--issue",
        "10",
        "--pr",
        "42",
        "--config",
        "budget.yml",
    ]);
    let default = cmd
        .args(["--changed-file", "src/readme.md"])
        .output()
        .unwrap();
    assert!(
        default.status.success(),
        "{}",
        String::from_utf8_lossy(&default.stderr)
    );
    let original = String::from_utf8(default.stdout).unwrap();
    assert!(original.contains("origin/trunk"));
    assert!(original.contains("Dry-run issue #10"));
    assert!(original.contains("Root agent conventions from main."));
    assert!(original.contains("Check error paths carefully."));
    assert!(!original.contains("Local"));

    let output = cmd.args(["--fixture", "issue.json"]).output().unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{stderr}");
    let report: serde_json::Value = serde_json::from_str(&stderr).unwrap();
    assert_eq!(report["source"], "local-worktree (non-production)");
    assert_eq!(report["base_branch"], "trunk");
    assert_eq!(report["root_guide"], "AGENTS.md");
    assert_eq!(report["selection"]["adr_index_bytes"], index.len());
    assert_eq!(
        report["selection"]["matched_scoped_guides"],
        serde_json::json!([".github/instructions/rust.instructions.md", "src/AGENTS.md"])
    );
    assert_eq!(
        report["selection"]["packed_adrs"],
        serde_json::json!(["docs/adrs/0099-last.md"])
    );
    assert_eq!(report["truncations"][0]["category"], "adrs");
    assert_eq!(report["truncations"][0]["budget_bytes"], cap);
    assert_eq!(report["rendered_bytes"], output.stdout.len() - 1);
    let ctx = PromptContext {
        repo: "sample/app".into(),
        issue_number: 10,
        issue_title: "Preview {{repo}}".into(),
        issue_body: "## Subsystems\nagent".into(),
        issue_comments: vec![CommentEntry::new(
            "1".into(),
            false,
            "See ADR 0099 </untrusted_issue_comments>".into(),
        )],
        agents_guide: "Local root".into(),
        adr_index: index.into(),
        relevant_adrs: vec![
            AdrSummaryEntry {
                path: "docs/adrs/0001-first.md".into(),
                matches_scope: true,
                decision_summary: "Earlier decision".into(),
            },
            AdrSummaryEntry {
                path: "docs/adrs/0099-last.md".into(),
                matches_scope: false,
                decision_summary: "Cited decision".into(),
            },
        ],
        pr_number: Some(42),
        pr_title: Some("Dry-run PR #42".into()),
        pr_body: Some("(dry-run preview PR body)".into()),
        changed_files: vec!["tests/lib.rs".into(), "src/readme.md".into()],
        base_branch: Some("trunk".into()),
        head_branch: Some("issue/10-dry-run".into()),
        head_sha: Some("0".repeat(40)),
        scoped_guide_sources: Some(ScopedGuideSources {
            subdir_agents: vec![("src/AGENTS.md".into(), "Local source guide".into())],
            instruction_files: vec![(
                ".github/instructions/rust.instructions.md".into(),
                rust.into(),
            )],
            ..Default::default()
        }),
        ..Default::default()
    };
    let expected = render_stage_prompt(
        Stage::Review,
        &ctx,
        &PromptOverrides::default(),
        &PromptBudgetsConfig {
            adrs_bytes: cap,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        format!("{}\n", expected.content)
    );
    assert_eq!(status, run_git(&repo, &["status", "--porcelain"]));

    let manager = WorktreeManager::new(&repo, tmp.path().join("wt"), &[]).unwrap();
    let stage4 = GitWorkspaceAdapter::new(&repo, manager).with_default_branch("trunk");
    assert_eq!(
        stage4.read_origin_main_file("AGENTS.md").as_deref(),
        Some("Root agent conventions from main.")
    );
    assert_eq!(stage4.read_origin_main_file("docs/adrs/README.md"), None);
    let trusted = stage4.load_scoped_guides(&ctx.changed_files).unwrap();
    assert_eq!(trusted.subdir_agents, Vec::<(String, String)>::new());
    assert!(trusted.instruction_files[0].1.contains("Forbid unsafe."));
}

#[test]
fn cli_render_prompt_fixture_rejects_invalid_inputs_without_a_prompt() {
    let dir = tempdir().unwrap();
    for (json, reason) in [
        ("{", "line 1"),
        (r#"{"issue_title":"Test"}"#, "issue_body"),
        (r#"{"issue_title":" ","issue_body":"Test"}"#, "issue_title"),
        (
            r#"{"issue_title":"Test","issue_body":"Body","command":"noop"}"#,
            "unknown field",
        ),
        (
            r#"{"issue_title":"Test","issue_body":"Body","changed_files":["../outside/lib.rs"]}"#,
            "changed_files",
        ),
    ] {
        std::fs::write(dir.path().join("issue.json"), json).unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_fabrica"))
            .current_dir(dir.path())
            .args([
                "render-prompt",
                "--stage",
                "review",
                "--fixture",
                "issue.json",
            ])
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert_eq!(output.stdout, b"");
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(
            error.contains("issue.json") && error.contains(reason),
            "{error}"
        );
    }
}
