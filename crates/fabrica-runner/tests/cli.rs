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
