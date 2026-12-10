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
