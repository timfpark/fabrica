use serde_json::Value;
use std::process::Command;
use tempfile::tempdir;

fn fabrica_bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_fabrica"))
}

#[test]
fn version_command_reports_schema_versions_as_json() {
    let output = fabrica_bin()
        .args(["version", "--json"])
        .output()
        .expect("run fabrica version");
    assert!(output.status.success());

    let parsed: Value = serde_json::from_slice(&output.stdout).expect("valid JSON");
    assert_eq!(parsed["config_version"], 1);
    assert_eq!(parsed["telemetry_schema_version"], 1);
    assert_eq!(parsed["version"], env!("CARGO_PKG_VERSION"));
}

#[test]
fn doctor_fails_fast_on_unsupported_config_version_and_redacts_secrets() {
    let dir = tempdir().unwrap();
    let cfg_path = dir.path().join("bad-config.yml");
    std::fs::write(&cfg_path, "version: 99\n").unwrap();

    let synthetic_secret = "ghp_synthetic_secret_never_leak_99999";
    let output = fabrica_bin()
        .args([
            "doctor",
            "--config",
            &cfg_path.display().to_string(),
            "--json",
        ])
        .env("GH_TOKEN", synthetic_secret)
        .output()
        .expect("run fabrica doctor");

    assert!(!output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stdout.contains(synthetic_secret));
    assert!(!stderr.contains(synthetic_secret));

    let parsed: Value = serde_json::from_str(&stdout).expect("valid doctor JSON");
    assert_eq!(parsed["ok"], false);
    assert!(
        parsed["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["name"] == "config" && c["status"] == "fail")
    );
}

#[test]
fn doctor_rejects_disabled_heartbeat_when_telemetry_api_url_configured_and_redacts_ingest_token() {
    let dir = tempdir().unwrap();
    let cfg_path = dir.path().join("bad-telemetry.yml");
    std::fs::write(
        &cfg_path,
        "version: 1\nobservability:\n  telemetry_api_url: https://telemetry.example.com\n  heartbeat_interval_seconds: 0\n",
    )
    .unwrap();

    let synthetic_ingest = "fabrica_ingest_secret_never_leak_99999";
    let output = fabrica_bin()
        .args([
            "doctor",
            "--config",
            &cfg_path.display().to_string(),
            "--json",
        ])
        .env("FABRICA_TELEMETRY_INGEST_TOKEN", synthetic_ingest)
        .output()
        .expect("run fabrica doctor");

    assert!(!output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stdout.contains(synthetic_ingest));
    assert!(!stderr.contains(synthetic_ingest));

    let parsed: Value = serde_json::from_str(&stdout).expect("valid doctor JSON");
    assert_eq!(parsed["ok"], false);
    assert!(parsed["checks"].as_array().unwrap().iter().any(|c| {
        c["name"] == "config"
            && c["status"] == "fail"
            && c["detail"]
                .as_str()
                .is_some_and(|d| d.contains("heartbeat_interval_seconds"))
    }));
}

#[test]
fn doctor_and_run_reject_native_dependency_source_on_issue_backend() {
    let dir = tempdir().unwrap();
    let cfg_path = dir.path().join("native-deps.yml");
    std::fs::write(
        &cfg_path,
        "version: 1\nrepo: acme/demo\nbacklog:\n  backend: issue\n  dependency_source: native\n",
    )
    .unwrap();

    let doctor_out = fabrica_bin()
        .args([
            "doctor",
            "--config",
            &cfg_path.display().to_string(),
            "--json",
        ])
        .output()
        .expect("run fabrica doctor");

    assert!(!doctor_out.status.success());
    let stdout = String::from_utf8_lossy(&doctor_out.stdout);
    let parsed: Value = serde_json::from_str(&stdout).expect("valid doctor JSON");
    assert_eq!(parsed["ok"], false);
    assert!(parsed["checks"].as_array().unwrap().iter().any(|c| {
        c["name"] == "backlog_dependency_source"
            && c["status"] == "fail"
            && c["detail"]
                .as_str()
                .is_some_and(|d| d.contains("native") && d.contains("blocked_by"))
    }));

    let run_out = fabrica_bin()
        .args(["run", "--config", &cfg_path.display().to_string(), "--once"])
        .output()
        .expect("run fabrica run");
    assert!(!run_out.status.success());
    let stderr = String::from_utf8_lossy(&run_out.stderr);
    assert!(
        stderr.contains("backlog_dependency_source") && stderr.contains("native"),
        "expected startup preflight to report backlog_dependency_source failure, stderr={stderr}"
    );
}

#[test]
fn init_skip_github_dry_run_and_idempotent_scaffolding_work_without_clobbering() {
    let dir = tempdir().unwrap();

    // 1. Dry-run plans all starter files without writing any of them.
    let dry_out = fabrica_bin()
        .args([
            "init",
            "--repo",
            "acme/demo",
            "--dir",
            &dir.path().display().to_string(),
            "--skip-github",
            "--dry-run",
            "--json",
        ])
        .output()
        .expect("run fabrica init --dry-run");
    assert!(dry_out.status.success());
    let dry_json: Value = serde_json::from_slice(&dry_out.stdout).expect("valid init JSON");
    assert_eq!(dry_json["ok"], true);
    assert_eq!(dry_json["dry_run"], true);
    assert!(!dir.path().join(".fabrica/config.yml").exists());
    assert!(
        !dir.path()
            .join(".github/ISSUE_TEMPLATE/work-item.yml")
            .exists()
    );

    // 2. Live run creates starter `.fabrica/config.yml` and `.github/ISSUE_TEMPLATE/*`.
    let live_out = fabrica_bin()
        .args([
            "init",
            "--repo",
            "acme/demo",
            "--dir",
            &dir.path().display().to_string(),
            "--skip-github",
            "--json",
        ])
        .output()
        .expect("run fabrica init");
    assert!(live_out.status.success());
    let live_json: Value = serde_json::from_slice(&live_out.stdout).expect("valid init JSON");
    assert_eq!(live_json["ok"], true);
    assert!(dir.path().join(".fabrica/config.yml").exists());
    assert!(
        dir.path()
            .join(".github/ISSUE_TEMPLATE/config.yml")
            .exists()
    );
    assert!(
        dir.path()
            .join(".github/ISSUE_TEMPLATE/work-item.yml")
            .exists()
    );
    assert!(
        dir.path()
            .join(".github/ISSUE_TEMPLATE/bug-report.yml")
            .exists()
    );
    assert!(
        dir.path()
            .join(".github/ISSUE_TEMPLATE/adr-proposal.yml")
            .exists()
    );

    // 3. Customize `.fabrica/config.yml` and re-run: must preserve existing file idempotently.
    let custom_marker = "# custom team comment\nversion: 1\n";
    std::fs::write(dir.path().join(".fabrica/config.yml"), custom_marker).unwrap();

    let rerun_out = fabrica_bin()
        .args([
            "init",
            "--repo",
            "acme/demo",
            "--dir",
            &dir.path().display().to_string(),
            "--skip-github",
            "--json",
        ])
        .output()
        .expect("re-run fabrica init");
    assert!(rerun_out.status.success());
    let rerun_json: Value = serde_json::from_slice(&rerun_out.stdout).expect("valid init JSON");
    assert!(
        rerun_json["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item["status"] == "already_exists")
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join(".fabrica/config.yml")).unwrap(),
        custom_marker
    );
}

#[test]
fn run_exit_on_main_update_flags_enforce_cli_constraints() {
    let conflict = fabrica_bin()
        .args(["run", "--once", "--exit-on-main-update"])
        .output()
        .expect("run fabrica run with conflicting flags");
    assert!(!conflict.status.success());
    let stderr = String::from_utf8_lossy(&conflict.stderr);
    assert!(stderr.contains("--once") || stderr.contains("--exit-on-main-update"));

    let missing_enable = fabrica_bin()
        .args(["run", "--update-baseline-sha", "abcdef123456"])
        .output()
        .expect("run fabrica run without --exit-on-main-update");
    assert!(!missing_enable.status.success());
}

#[test]
fn doctor_validates_trusted_agent_login_cli_and_env_overrides() {
    let dir = tempdir().unwrap();
    let cfg_path = dir.path().join("config.yml");
    std::fs::write(&cfg_path, "version: 1\nrepo: acme/demo\n").unwrap();

    // Invalid CLI --trusted-agent-login fails config check cleanly.
    let bad_cli = fabrica_bin()
        .args([
            "doctor",
            "--config",
            &cfg_path.display().to_string(),
            "--trusted-agent-login",
            "bad--login[bot]",
            "--json",
        ])
        .env_remove("FABRICA_TRUSTED_AGENT_LOGINS")
        .output()
        .expect("run fabrica doctor with invalid --trusted-agent-login");
    assert!(!bad_cli.status.success());
    let cli_json: Value = serde_json::from_slice(&bad_cli.stdout).expect("valid doctor JSON");
    assert!(cli_json["checks"].as_array().unwrap().iter().any(|c| {
        c["name"] == "config"
            && c["status"] == "fail"
            && c["detail"]
                .as_str()
                .is_some_and(|d| d.contains("--trusted-agent-login"))
    }));

    // Invalid FABRICA_TRUSTED_AGENT_LOGINS fails config check cleanly.
    let bad_env = fabrica_bin()
        .args([
            "doctor",
            "--config",
            &cfg_path.display().to_string(),
            "--json",
        ])
        .env("FABRICA_TRUSTED_AGENT_LOGINS", "valid[bot],bad/login")
        .output()
        .expect("run fabrica doctor with invalid FABRICA_TRUSTED_AGENT_LOGINS");
    assert!(!bad_env.status.success());
    let env_json: Value = serde_json::from_slice(&bad_env.stdout).expect("valid doctor JSON");
    assert!(env_json["checks"].as_array().unwrap().iter().any(|c| {
        c["name"] == "config"
            && c["status"] == "fail"
            && c["detail"]
                .as_str()
                .is_some_and(|d| d.contains("FABRICA_TRUSTED_AGENT_LOGINS"))
    }));

    // Valid repeatable --trusted-agent-login passes config check.
    let good_cli = fabrica_bin()
        .args([
            "doctor",
            "--config",
            &cfg_path.display().to_string(),
            "--trusted-agent-login",
            "Octo-Agent-Alejandro[BOT]",
            "--trusted-agent-login",
            "octo-agent-beatriz[bot]",
            "--json",
        ])
        .env_remove("FABRICA_TRUSTED_AGENT_LOGINS")
        .output()
        .expect("run fabrica doctor with valid --trusted-agent-login");
    let good_json: Value = serde_json::from_slice(&good_cli.stdout).expect("valid doctor JSON");
    assert!(
        good_json["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["name"] == "config" && c["status"] == "pass"),
        "checks={good_json}"
    );
}

#[cfg(unix)]
#[test]
fn tools_run_agent_exits_immediately_on_duplicate_instance_exit_code() {
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::time::Instant;

    let dir = tempdir().unwrap();
    let repo_dir = dir.path();
    let scratch_dir = tempdir().unwrap();

    // Initialize a minimal clean git repository with a copy of `tools/run-agent`.
    let run_git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(repo_dir)
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    run_git(&["init", "-b", "main"]);
    run_git(&["config", "user.name", "Test User"]);
    run_git(&["config", "user.email", "test@example.com"]);

    let tools_dir = repo_dir.join("tools");
    std::fs::create_dir_all(&tools_dir).unwrap();
    let src_run_agent = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tools/run-agent")
        .canonicalize()
        .expect("locate tools/run-agent");
    let dst_run_agent = tools_dir.join("run-agent");
    std::fs::copy(&src_run_agent, &dst_run_agent).unwrap();
    std::fs::set_permissions(&dst_run_agent, std::fs::Permissions::from_mode(0o755)).unwrap();

    run_git(&["add", "tools/run-agent"]);
    run_git(&["commit", "-m", "chore: seed run-agent"]);
    let head_sha = run_git(&["rev-parse", "HEAD"]);
    let short_sha = &head_sha[..12];

    // Stage a fake cached `fabrica` binary outside `repo_dir` (so `git status --porcelain`
    // stays clean) that reports the matching commit SHA on `version` and exits with code 78
    // (duplicate instance) on `run`.
    let target_dir = scratch_dir.path().join("target-cache");
    let bin_cache_dir = target_dir.join("fabrica-agent-bins");
    std::fs::create_dir_all(&bin_cache_dir).unwrap();
    let fake_bin = bin_cache_dir.join(format!("fabrica-{short_sha}"));
    let runs_log = scratch_dir.path().join("invocations.log");
    let script = format!(
        "#!/usr/bin/env bash\nif [[ \"${{1:-}}\" == \"version\" ]]; then\n  echo \"fabrica 0.1.0 ({short_sha}, test)\"\n  exit 0\nfi\necho \"$*\" >> \"{}\"\necho \"fatal_config_error: duplicate runner instance\" >&2\nexit 78\n",
        runs_log.display()
    );
    std::fs::write(&fake_bin, script).unwrap();
    std::fs::set_permissions(&fake_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

    let started = Instant::now();
    let output = Command::new(&dst_run_agent)
        .args(["--no-pull", "--retry-delay", "60", "--max-runs", "3"])
        .current_dir(repo_dir)
        .env("CARGO_TARGET_DIR", &target_dir)
        .output()
        .expect("run tools/run-agent");
    let elapsed = started.elapsed();

    assert_eq!(
        output.status.code(),
        Some(78),
        "expected exit code 78, stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        elapsed.as_secs() < 15,
        "tools/run-agent should fail fast without sleeping retry delay (elapsed: {elapsed:?})"
    );
    let invocations = std::fs::read_to_string(&runs_log).unwrap();
    assert_eq!(
        invocations.lines().count(),
        1,
        "fabrica run should only be invoked once before failing fast"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("Duplicate runner instance detected"));
}
