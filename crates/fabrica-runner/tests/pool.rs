use serde_json::Value;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::Command;
use std::thread;
use tempfile::tempdir;

fn fabrica_bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_fabrica"))
}

fn generate_test_rsa_pem(path: &Path) {
    let output = Command::new("openssl")
        .args(["genrsa", "-out", &path.display().to_string(), "2048"])
        .output()
        .expect("openssl genrsa should run");
    assert!(output.status.success(), "openssl genrsa failed");
}

fn write_legacy_pool_json(pool_dir: &Path, alejandro_key: &Path, readonly_key: &Path) {
    let pool_json = format!(
        r#"{{
  "version": 1,
  "repo": "acme/demo",
  "read_only_app": {{
    "display_name": "Read-only",
    "slug_key": "readonly",
    "app_id": "10001",
    "app_slug": "acme-agent-readonly",
    "app_name": "acme-agent-readonly",
    "bot_login": "acme-agent-readonly[bot]",
    "key_file": "{}",
    "html_url": "https://github.com/apps/acme-agent-readonly",
    "created_at": "2026-12-11T00:00:00.000Z"
  }},
  "agents": {{
    "alejandro": {{
      "letter": "A",
      "display_name": "Alejandro",
      "slug_key": "alejandro",
      "gender": "M",
      "app_id": "20001",
      "app_slug": "acme-agent-alejandro",
      "app_name": "acme-agent-alejandro",
      "bot_login": "acme-agent-alejandro[bot]",
      "key_file": "{}",
      "html_url": "https://github.com/apps/acme-agent-alejandro",
      "created_at": "2026-12-11T00:00:00.000Z"
    }}
  }}
}}"#,
        readonly_key.display(),
        alejandro_key.display()
    );
    std::fs::write(pool_dir.join("pool.json"), pool_json).unwrap();
}

fn spawn_mock_github(
    responses: Vec<(&'static str, u16, &'static str)>,
) -> (String, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = thread::spawn(move || {
        for (expected_prefix, status_code, body) in responses {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 8192];
            let n = stream.read(&mut buf).unwrap();
            let req = String::from_utf8_lossy(&buf[..n]);
            let first_line = req.lines().next().unwrap_or("");
            assert!(
                first_line.starts_with(expected_prefix),
                "expected '{expected_prefix}', got '{first_line}'"
            );
            let reason = match status_code {
                200 => "OK",
                201 => "Created",
                _ => "Error",
            };
            let resp = format!(
                "HTTP/1.1 {status_code} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(resp.as_bytes()).unwrap();
        }
    });
    (format!("http://{addr}"), handle)
}

#[test]
fn pool_roster_resolves_origin_remote_and_supports_flags_and_json() {
    let repo_dir = tempdir().unwrap();
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(repo_dir.path())
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .args([
                "remote",
                "add",
                "origin",
                "https://github.com/acme/widget.git",
            ])
            .current_dir(repo_dir.path())
            .status()
            .unwrap()
            .success()
    );

    let out = fabrica_bin()
        .args(["pool", "roster", "--count", "4", "--json"])
        .current_dir(repo_dir.path())
        .output()
        .expect("run fabrica pool roster");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let parsed: Value = serde_json::from_slice(&out.stdout).expect("valid roster JSON");
    assert_eq!(parsed["repo"], "acme/widget");
    assert_eq!(parsed["prefix"], "acme-agent");
    let agents = parsed["agents"].as_array().unwrap();
    assert_eq!(agents.len(), 4);
    assert_eq!(agents[0]["name"], "Alejandro");
    assert_eq!(agents[0]["app_name"], "acme-agent-alejandro");
    assert_eq!(agents[3]["name"], "Daniela");

    let per_repo_out = fabrica_bin()
        .args([
            "pool",
            "roster",
            "--repo",
            "acme/widget",
            "--per-repo",
            "--name",
            "beatriz",
            "--json",
        ])
        .output()
        .expect("run fabrica pool roster --per-repo");
    assert!(per_repo_out.status.success());
    let per_repo_json: Value = serde_json::from_slice(&per_repo_out.stdout).unwrap();
    assert_eq!(per_repo_json["prefix"], "acme-widget");
    assert_eq!(
        per_repo_json["agents"][0]["app_name"],
        "acme-widget-beatriz"
    );
}

#[test]
fn pool_env_reads_legacy_pool_json_and_emits_shell_and_dotenv() {
    let dir = tempdir().unwrap();
    let alejandro_key = dir.path().join("alejandro.pem");
    let ro_key = dir.path().join("readonly.pem");
    std::fs::write(&alejandro_key, "dummy").unwrap();
    std::fs::write(&ro_key, "dummy").unwrap();
    write_legacy_pool_json(dir.path(), &alejandro_key, &ro_key);

    let shell_out = fabrica_bin()
        .args([
            "pool",
            "env",
            "--repo",
            "acme/demo",
            "--pool-dir",
            &dir.path().display().to_string(),
            "--name",
            "alejandro",
            "--format",
            "shell",
        ])
        .output()
        .expect("run fabrica pool env shell");
    assert!(shell_out.status.success());
    let shell_stdout = String::from_utf8_lossy(&shell_out.stdout);
    assert!(shell_stdout.contains("export FABRICA_REPO='acme/demo'"));
    assert!(shell_stdout.contains("export FABRICA_AGENT_APP_ID='20001'"));
    assert!(shell_stdout.contains("export FABRICA_GITHUB_READ_APP_ID='10001'"));
    assert!(
        shell_stdout.contains("export FABRICA_TRUSTED_AGENT_LOGINS='acme-agent-alejandro[bot]'")
    );
    assert!(!shell_stdout.contains("acme-agent-readonly[bot]"));
    assert!(shell_stdout.ends_with("unset GH_TOKEN\n"));

    let dotenv_out = fabrica_bin()
        .args([
            "pool",
            "env",
            "--repo",
            "acme/demo",
            "--pool-dir",
            &dir.path().display().to_string(),
            "--format",
            "dotenv",
        ])
        .output()
        .expect("run fabrica pool env dotenv");
    assert!(dotenv_out.status.success());
    let dotenv_stdout = String::from_utf8_lossy(&dotenv_out.stdout);
    assert!(dotenv_stdout.contains("FABRICA_REPO=acme/demo\n"));
    assert!(dotenv_stdout.contains("FABRICA_GITHUB_READ_APP_ID=10001\n"));
    assert!(dotenv_stdout.contains("FABRICA_RO_APP_KEY_PATH="));
    assert!(dotenv_stdout.contains("FABRICA_TRUSTED_AGENT_LOGINS=acme-agent-alejandro[bot]\n"));
    assert!(!dotenv_stdout.contains("acme-agent-readonly[bot]"));
    assert!(dotenv_stdout.contains("FABRICA_ALEJANDRO_APP_ID=20001\n"));
    assert!(dotenv_stdout.contains("FABRICA_ALEJANDRO_APP_KEY_PATH="));
}

#[test]
fn pool_env_shell_round_trips_metacharacters_without_expansion_or_execution() {
    let dir = tempdir().unwrap();
    let sentinel = dir.path().join("injected.sentinel");

    let agent_key_name = "agent 'quote' \"dq\" \\bs $VAR $(touch injected.sentinel) `touch injected.sentinel`\nline2.pem";
    let ro_key_name = "ro 'quote' \"dq\" \\bs $VAR $(touch injected.sentinel) `touch injected.sentinel`\nline2.pem";
    let agent_key = dir.path().join(agent_key_name);
    let ro_key = dir.path().join(ro_key_name);
    std::fs::write(&agent_key, "dummy").unwrap();
    std::fs::write(&ro_key, "dummy").unwrap();

    let agent_key_str = agent_key.display().to_string();
    let ro_key_str = ro_key.display().to_string();
    let agent_app_id =
        "20001 'a' \"b\" \\c $VAR $(touch injected.sentinel) `touch injected.sentinel`\nline2";
    let ro_app_id =
        "10001 'a' \"b\" \\c $VAR $(touch injected.sentinel) `touch injected.sentinel`\nline2";

    let pool_json = serde_json::json!({
        "version": 1,
        "repo": "acme/demo",
        "read_only_app": {
            "display_name": "Read-only",
            "slug_key": "readonly",
            "app_id": ro_app_id,
            "app_slug": "acme-agent-readonly",
            "app_name": "acme-agent-readonly",
            "bot_login": "acme-agent-readonly[bot]",
            "key_file": ro_key_str,
            "html_url": "https://github.com/apps/acme-agent-readonly",
            "created_at": "2026-12-11T00:00:00.000Z"
        },
        "agents": {
            "alejandro": {
                "letter": "A",
                "display_name": "Alejandro",
                "slug_key": "alejandro",
                "gender": "M",
                "app_id": agent_app_id,
                "app_slug": "acme-agent-alejandro",
                "app_name": "acme-agent-alejandro",
                "bot_login": "acme-agent-alejandro[bot]",
                "key_file": agent_key_str,
                "html_url": "https://github.com/apps/acme-agent-alejandro",
                "created_at": "2026-12-11T00:00:00.000Z"
            }
        }
    });
    std::fs::write(
        dir.path().join("pool.json"),
        serde_json::to_string_pretty(&pool_json).unwrap(),
    )
    .unwrap();

    // 1. Single-agent `--format shell`
    let single_out = fabrica_bin()
        .args([
            "pool",
            "env",
            "--repo",
            "acme/demo",
            "--pool-dir",
            &dir.path().display().to_string(),
            "--name",
            "alejandro",
            "--format",
            "shell",
        ])
        .output()
        .expect("run fabrica pool env --name alejandro --format shell");
    assert!(
        single_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&single_out.stderr)
    );
    let single_exports = String::from_utf8(single_out.stdout).unwrap();

    let single_capture = dir.path().join("single_capture");
    std::fs::create_dir(&single_capture).unwrap();
    let sh_single = Command::new("sh")
        .current_dir(dir.path())
        .arg("-c")
        .arg(
            r#"
set -eu
eval "$EXPORTS"
printf '%s' "$FABRICA_REPO" > "$OUT_DIR/repo"
printf '%s' "$FABRICA_AGENT_APP_ID" > "$OUT_DIR/agent_app_id"
printf '%s' "$FABRICA_AGENT_APP_KEY_FILE" > "$OUT_DIR/agent_key_file"
printf '%s' "$FABRICA_GITHUB_READ_APP_ID" > "$OUT_DIR/ro_app_id"
printf '%s' "$FABRICA_GITHUB_READ_APP_KEY_FILE" > "$OUT_DIR/ro_key_file"
printf '%s' "$FABRICA_TRUSTED_AGENT_LOGINS" > "$OUT_DIR/trusted_logins"
printf '%s' "${GH_TOKEN-UNSET}" > "$OUT_DIR/gh_token"
"#,
        )
        .env("EXPORTS", &single_exports)
        .env("OUT_DIR", &single_capture)
        .env("VAR", "EXPANDED")
        .env("GH_TOKEN", "should-be-unset")
        .output()
        .expect("run sh eval on single-agent exports");
    assert!(
        sh_single.status.success(),
        "sh single-agent eval failed: {}",
        String::from_utf8_lossy(&sh_single.stderr)
    );
    assert!(
        !sentinel.exists(),
        "single-agent eval executed injected command"
    );
    assert_eq!(
        std::fs::read_to_string(single_capture.join("repo")).unwrap(),
        "acme/demo"
    );
    assert_eq!(
        std::fs::read_to_string(single_capture.join("agent_app_id")).unwrap(),
        agent_app_id
    );
    assert_eq!(
        std::fs::read_to_string(single_capture.join("agent_key_file")).unwrap(),
        agent_key_str
    );
    assert_eq!(
        std::fs::read_to_string(single_capture.join("ro_app_id")).unwrap(),
        ro_app_id
    );
    assert_eq!(
        std::fs::read_to_string(single_capture.join("ro_key_file")).unwrap(),
        ro_key_str
    );
    assert_eq!(
        std::fs::read_to_string(single_capture.join("trusted_logins")).unwrap(),
        "acme-agent-alejandro[bot]"
    );
    assert_eq!(
        std::fs::read_to_string(single_capture.join("gh_token")).unwrap(),
        "UNSET"
    );

    // 2. Full-pool `--format shell`
    let full_out = fabrica_bin()
        .args([
            "pool",
            "env",
            "--repo",
            "acme/demo",
            "--pool-dir",
            &dir.path().display().to_string(),
            "--format",
            "shell",
        ])
        .output()
        .expect("run fabrica pool env --format shell");
    assert!(
        full_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&full_out.stderr)
    );
    let full_exports = String::from_utf8(full_out.stdout).unwrap();

    let full_capture = dir.path().join("full_capture");
    std::fs::create_dir(&full_capture).unwrap();
    let sh_full = Command::new("sh")
        .current_dir(dir.path())
        .arg("-c")
        .arg(
            r#"
set -eu
fabrica() {
    printf '%s' "$1" > "$OUT_DIR/subcmd"
    printf '%s' "$FABRICA_AGENT_APP_ID" > "$OUT_DIR/agent_app_id"
    printf '%s' "$FABRICA_AGENT_APP_KEY_FILE" > "$OUT_DIR/agent_key_file"
    printf '%s' "$FABRICA_GITHUB_READ_APP_ID" > "$OUT_DIR/ro_app_id"
    printf '%s' "$FABRICA_GITHUB_READ_APP_KEY_FILE" > "$OUT_DIR/ro_key_file"
    printf '%s' "$FABRICA_TRUSTED_AGENT_LOGINS" > "$OUT_DIR/trusted_logins"
}
eval "$EXPORTS"
"#,
        )
        .env("EXPORTS", &full_exports)
        .env("OUT_DIR", &full_capture)
        .env("VAR", "EXPANDED")
        .output()
        .expect("run sh eval on full-pool exports");
    assert!(
        sh_full.status.success(),
        "sh full-pool eval failed: {}",
        String::from_utf8_lossy(&sh_full.stderr)
    );
    assert!(
        !sentinel.exists(),
        "full-pool eval executed injected command"
    );
    assert_eq!(
        std::fs::read_to_string(full_capture.join("subcmd")).unwrap(),
        "doctor"
    );
    assert_eq!(
        std::fs::read_to_string(full_capture.join("agent_app_id")).unwrap(),
        agent_app_id
    );
    assert_eq!(
        std::fs::read_to_string(full_capture.join("agent_key_file")).unwrap(),
        agent_key_str
    );
    assert_eq!(
        std::fs::read_to_string(full_capture.join("ro_app_id")).unwrap(),
        ro_app_id
    );
    assert_eq!(
        std::fs::read_to_string(full_capture.join("ro_key_file")).unwrap(),
        ro_key_str
    );
    assert_eq!(
        std::fs::read_to_string(full_capture.join("trusted_logins")).unwrap(),
        "acme-agent-alejandro[bot]"
    );
}

fn mock_pool_status() -> (String, thread::JoinHandle<()>) {
    mock_pool_status_with_agent(
        r#"{"id":901,"permissions":{"metadata":"read","contents":"write","issues":"write","pull_requests":"write","actions":"write"}}"#,
    )
}

fn mock_pool_status_with_agent(installation: &'static str) -> (String, thread::JoinHandle<()>) {
    spawn_mock_github(vec![
        (
            "GET /app ",
            200,
            r#"{"id":20001,"slug":"acme-agent-alejandro","name":"acme-agent-alejandro"}"#,
        ),
        ("GET /repos/acme/demo/installation ", 200, installation),
        (
            "GET /app ",
            200,
            r#"{"id":10001,"slug":"acme-agent-readonly","name":"acme-agent-readonly"}"#,
        ),
        (
            "GET /repos/acme/demo/installation ",
            200,
            r#"{"id":902,"permissions":{"metadata":"read","contents":"read","issues":"read","pull_requests":"read","actions":"read","checks":"read"}}"#,
        ),
    ])
}

fn run_pool_status_with_config(
    policy: &str,
    mock: impl Fn() -> (String, thread::JoinHandle<()>),
) -> (String, Value) {
    let dir = tempdir().unwrap();
    let agent_key = dir.path().join("alejandro.pem");
    let ro_key = dir.path().join("readonly.pem");
    generate_test_rsa_pem(&agent_key);
    generate_test_rsa_pem(&ro_key);
    write_legacy_pool_json(dir.path(), &agent_key, &ro_key);

    let config = dir.path().join("policy.yml");
    std::fs::write(&config, policy).unwrap();
    let run = |args: &[&str]| {
        let (base_url, server) = mock();
        let output = fabrica_bin()
            .args(["pool", "status", "--repo", "acme/demo", "--pool-dir"])
            .arg(dir.path())
            .arg("--config")
            .arg(&config)
            .args(args)
            .env("FABRICA_GITHUB_API_BASE_URL", base_url)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        server.join().unwrap();
        String::from_utf8(output.stdout).unwrap()
    };
    (run(&[]), serde_json::from_str(&run(&["--json"])).unwrap())
}

#[test]
fn pool_status_respects_commit_status_polling_in_explicit_config() {
    // Isolate Commit Status diagnostics from the missing Checks grant.
    let policy = "version: 1\nchecks:\n  github_check_runs:\n    mode: off\n";
    let (text, report) = run_pool_status_with_config(policy, mock_pool_status);
    assert_eq!(text.matches("[WARN]").count(), 2);
    assert_eq!(text.matches("statuses: read missing").count(), 2);
    for app in [&report["agents"][0], &report["read_only_app"]] {
        assert_eq!(app["statuses_read"], false);
    }

    let policy = format!("{policy}  include_commit_statuses: false\n");
    let (text, report) = run_pool_status_with_config(&policy, mock_pool_status);
    assert_eq!(text.matches("[PASS]").count(), 2, "{text}");
    assert!(!text.contains("[WARN]"));
    assert!(!text.contains("statuses: read"));
    assert!(!text.contains("/permissions"));
    for app in [&report["agents"][0], &report["read_only_app"]] {
        assert!(app.get("statuses_read").is_none());
        assert!(app.get("checks_write").is_none());
        assert!(app.get("administration_write").is_none());
        let detail = app["detail"].as_str().unwrap();
        assert!(detail.contains("Commit Status polling disabled"));
        assert!(!detail.contains("statuses: read"));
    }
}

#[test]
fn pool_status_warns_for_administration_write_with_optional_checks_disabled() {
    let policy = "version: 1\nchecks:\n  include_commit_statuses: false\n  github_check_runs:\n    mode: off\n";
    let (text, report) = run_pool_status_with_config(policy, || {
        mock_pool_status_with_agent(
            r#"{"id":901,"permissions":{"metadata":"read","contents":"write","issues":"write","pull_requests":"write","actions":"write","administration":"write"}}"#,
        )
    });

    assert!(text.contains("  [WARN] Alejandro"), "{text}");
    assert!(!text.contains("[PASS] Alejandro"));
    assert!(text.contains("remove administration: write"));
    let agent = &report["agents"][0];
    assert_eq!(agent["ok"], true);
    assert_eq!(agent["administration_write"], true);
    assert!(agent.get("statuses_read").is_none());
    assert!(agent.get("checks_write").is_none());
    assert!(
        report["read_only_app"]
            .get("administration_write")
            .is_none()
    );
}

#[test]
fn pool_status_and_mint_verify_permissions_and_exit_nonzero_on_violations() {
    let dir = tempdir().unwrap();
    let alejandro_key = dir.path().join("alejandro.pem");
    let ro_key = dir.path().join("readonly.pem");
    generate_test_rsa_pem(&alejandro_key);
    generate_test_rsa_pem(&ro_key);
    write_legacy_pool_json(dir.path(), &alejandro_key, &ro_key);

    // 1. Passing `pool status --json`
    let (base_url, server) = mock_pool_status();

    let status_out = fabrica_bin()
        .args([
            "pool",
            "status",
            "--repo",
            "acme/demo",
            "--pool-dir",
            &dir.path().display().to_string(),
            "--json",
        ])
        .env("FABRICA_GITHUB_API_BASE_URL", &base_url)
        .output()
        .expect("run fabrica pool status");
    server.join().unwrap();
    assert!(
        status_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&status_out.stderr)
    );
    let status_json: Value = serde_json::from_slice(&status_out.stdout).unwrap();
    assert_eq!(status_json["ok"], true);
    assert_eq!(status_json["agents"][0]["installation_id"], 901);
    assert_eq!(status_json["agents"][0]["statuses_read"], false);
    assert_eq!(status_json["agents"][0]["checks_write"], false);
    assert!(status_json["read_only_app"].get("checks_write").is_none());
    let detail = status_json["agents"][0]["detail"].as_str().unwrap();
    assert!(detail.contains("checks: write missing"));
    assert!(detail.contains("statuses: read"));
    assert!(detail.contains("https://github.com/settings/apps/acme-agent-alejandro/permissions"));
    assert!(detail.contains("accept"));
    assert_eq!(status_json["read_only_app"]["installation_id"], 902);

    // 2. Successful `pool mint --name alejandro` and `pool mint --name readonly`
    let (base_url, server) = spawn_mock_github(vec![
        (
            "GET /repos/acme/demo/installation ",
            200,
            r#"{"id":901,"permissions":{"metadata":"read","contents":"write","issues":"write","pull_requests":"write","actions":"write"}}"#,
        ),
        (
            "POST /app/installations/901/access_tokens ",
            201,
            r#"{"token":"ghs_cli_agent_token_123","permissions":{"metadata":"read","contents":"write","issues":"write","pull_requests":"write","actions":"write"}}"#,
        ),
        (
            "GET /repos/acme/demo/installation ",
            200,
            r#"{"id":902,"permissions":{"metadata":"read","contents":"read","issues":"read"}}"#,
        ),
        (
            "POST /app/installations/902/access_tokens ",
            201,
            r#"{"token":"ghs_cli_readonly_token_456","permissions":{"metadata":"read","contents":"read","issues":"read"}}"#,
        ),
    ]);

    let mint_agent = fabrica_bin()
        .args([
            "pool",
            "mint",
            "--name",
            "alejandro",
            "--repo",
            "acme/demo",
            "--pool-dir",
            &dir.path().display().to_string(),
        ])
        .env("FABRICA_GITHUB_API_BASE_URL", &base_url)
        .output()
        .expect("run fabrica pool mint alejandro");
    assert!(mint_agent.status.success());
    assert_eq!(
        String::from_utf8_lossy(&mint_agent.stdout).trim(),
        "ghs_cli_agent_token_123"
    );

    let mint_ro = fabrica_bin()
        .args([
            "pool",
            "mint",
            "--name",
            "readonly",
            "--repo",
            "acme/demo",
            "--pool-dir",
            &dir.path().display().to_string(),
        ])
        .env("FABRICA_GITHUB_API_BASE_URL", &base_url)
        .output()
        .expect("run fabrica pool mint readonly");
    server.join().unwrap();
    assert!(mint_ro.status.success());
    assert_eq!(
        String::from_utf8_lossy(&mint_ro.stdout).trim(),
        "ghs_cli_readonly_token_456"
    );

    // 3. Reject non-read-only permissions on `pool mint --name readonly` with non-zero exit
    let (base_url, server) = spawn_mock_github(vec![(
        "GET /repos/acme/demo/installation ",
        200,
        r#"{"id":902,"permissions":{"metadata":"read","issues":"write"}}"#,
    )]);
    let bad_ro = fabrica_bin()
        .args([
            "pool",
            "mint",
            "--name",
            "readonly",
            "--repo",
            "acme/demo",
            "--pool-dir",
            &dir.path().display().to_string(),
        ])
        .env("FABRICA_GITHUB_API_BASE_URL", &base_url)
        .output()
        .expect("run fabrica pool mint readonly with write perms");
    server.join().unwrap();
    assert!(!bad_ro.status.success());
    let stderr = String::from_utf8_lossy(&bad_ro.stderr);
    assert!(stderr.contains("error:"));
    assert!(stderr.contains("issues"));
}

#[test]
fn pool_provision_dry_run_previews_plan_without_mutating_disk_and_rejects_flag_conflicts() {
    let tmp = tempdir().unwrap();
    let pool_dir = tmp.path().join("uncreated-pool");

    let dry_run_out = fabrica_bin()
        .args([
            "pool",
            "provision",
            "--repo",
            "acme/demo",
            "--count",
            "2",
            "--org",
            "acme-org",
            "--pool-dir",
            &pool_dir.display().to_string(),
            "--no-browser",
            "--dry-run",
        ])
        .output()
        .expect("run fabrica pool provision --dry-run");
    assert!(
        dry_run_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&dry_run_out.stderr)
    );
    assert!(!pool_dir.exists(), "--dry-run must not create pool_dir");

    let stdout = String::from_utf8_lossy(&dry_run_out.stdout);
    assert!(stdout.contains("[dry-run] Target repository: acme/demo"));
    assert!(stdout.contains("[dry-run] Registration host: org 'acme-org'"));
    assert!(stdout.contains("acme-org-agent-alejandro"));
    assert!(stdout.contains("acme-org-agent-beatriz"));
    assert!(stdout.contains("acme-org-agent-readonly"));
    assert!(stdout.contains("Agent write permissions:"));
    assert!(stdout.contains("Read-only App permissions:"));

    // Single-agent --name + --skip-readonly dry-run
    let single_out = fabrica_bin()
        .args([
            "pool",
            "provision",
            "--repo",
            "acme/demo",
            "--name",
            "eduardo",
            "--skip-readonly",
            "--per-repo",
            "--pool-dir",
            &pool_dir.display().to_string(),
            "--dry-run",
        ])
        .output()
        .expect("run fabrica pool provision --name eduardo --dry-run");
    assert!(single_out.status.success());
    let single_stdout = String::from_utf8_lossy(&single_out.stdout);
    assert!(single_stdout.contains("acme-demo-eduardo"));
    assert!(!single_stdout.contains("Read-only (shared)"));
    assert!(!pool_dir.exists());

    // Conflicting flags (--readonly-only + --skip-readonly) rejected by CLI
    let conflict = fabrica_bin()
        .args([
            "pool",
            "provision",
            "--repo",
            "acme/demo",
            "--readonly-only",
            "--skip-readonly",
            "--dry-run",
        ])
        .output()
        .expect("run conflicting flags");
    assert!(!conflict.status.success());
}

#[test]
fn pool_provision_webhook_preview_is_offline_and_rejects_unsafe_inputs() {
    let tmp = tempdir().unwrap();
    let pool = tmp.path().join("pool");
    std::fs::create_dir(&pool).unwrap();
    let secret = tmp.path().join("hook.key");
    let url = "https://receiver.example/v1/webhooks/github";
    let preview = |url: Option<&str>, file: Option<&Path>, skip: bool| {
        let mut cmd = fabrica_bin();
        cmd.args([
            "pool",
            "provision",
            "--repo",
            "acme/demo",
            "--dry-run",
            "--pool-dir",
        ])
        .arg(&pool);
        if let Some(url) = url {
            cmd.args(["--webhook-url", url]);
        }
        if let Some(file) = file {
            cmd.arg("--webhook-secret-file").arg(file);
        }
        if skip {
            cmd.arg("--skip-readonly");
        }
        cmd.output().unwrap()
    };
    let ok = preview(Some(url), Some(&secret), false);
    assert!(
        ok.status.success(),
        "{}",
        String::from_utf8_lossy(&ok.stderr)
    );
    assert!(String::from_utf8_lossy(&ok.stdout).contains("Read-only App webhook"));
    assert!(!secret.exists());
    assert!(pool.read_dir().unwrap().next().is_none());
    assert!(!preview(None, Some(&secret), false).status.success());
    assert!(!preview(Some(url), None, false).status.success());
    assert!(!preview(Some(url), Some(&secret), true).status.success());
    for invalid in [
        "http://localhost/hook",
        "https:///hook",
        "https://user:private-value@example.org",
        "https://example.org/?private-value",
        "https://example.org/#private-value",
    ] {
        let result = preview(Some(invalid), Some(&secret), false);
        assert!(!result.status.success());
        assert!(!String::from_utf8_lossy(&result.stderr).contains("private-value"));
    }

    let checkout = tmp.path().join("checkout");
    std::fs::create_dir(&checkout).unwrap();
    std::fs::write(checkout.join(".git"), "gitdir: elsewhere").unwrap();
    #[cfg(unix)]
    {
        let alias = tmp.path().join("alias");
        std::os::unix::fs::symlink(&checkout, &alias).unwrap();
        assert!(
            !preview(Some(url), Some(&alias.join("hook.key")), false)
                .status
                .success()
        );
        let dangling = tmp.path().join("dangling");
        std::os::unix::fs::symlink(&secret, &dangling).unwrap();
        assert!(!preview(Some(url), Some(&dangling), false).status.success());
    }
    std::fs::write(&secret, "keep").unwrap();
    for path in [
        Path::new("relative").to_owned(),
        checkout.join("hook.key"),
        pool.join("pool.json"),
        pool.join("alejandro.pem"),
        pool.join("readonly.pem"),
        tmp.path().join("missing/hook.key"),
        secret.clone(),
    ] {
        assert!(!preview(Some(url), Some(&path), false).status.success());
    }
    assert_eq!(std::fs::read_to_string(secret).unwrap(), "keep");
}

#[test]
fn compose_example_forwards_trusted_agent_logins_from_dotenv_with_empty_default() {
    let compose_path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../deploy/compose.example.yml");
    let compose_yaml = std::fs::read_to_string(&compose_path)
        .expect("deploy/compose.example.yml should be readable");

    assert!(
        compose_yaml.contains("environment: &fabrica-common-env"),
        "expected shared &fabrica-common-env anchor in deploy/compose.example.yml"
    );
    assert!(
        compose_yaml.contains("FABRICA_TRUSTED_AGENT_LOGINS: ${FABRICA_TRUSTED_AGENT_LOGINS:-}"),
        "deploy/compose.example.yml must forward FABRICA_TRUSTED_AGENT_LOGINS with an empty default"
    );
    let lines: Vec<&str> = compose_yaml.lines().collect();
    for agent_service in ["  agent-alejandro:", "  agent-beatriz:", "  agent-carlos:"] {
        let start = lines
            .iter()
            .position(|line| line.trim_end() == agent_service)
            .unwrap_or_else(|| panic!("missing {agent_service} in deploy/compose.example.yml"));
        let service_block: Vec<&str> = lines[start + 1..]
            .iter()
            .copied()
            .take_while(|line| line.trim().is_empty() || line.starts_with("    "))
            .collect();
        assert!(
            service_block
                .iter()
                .any(|line| line.trim() == "<<: *fabrica-common-env"),
            "{agent_service} must inherit *fabrica-common-env so FABRICA_TRUSTED_AGENT_LOGINS reaches the container"
        );
    }
}

#[test]
fn tools_agent_pool_delegates_to_fabrica_pool_with_deprecation_notice() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let repo_root = manifest_dir
        .parent()
        .and_then(Path::parent)
        .expect("workspace root");
    let wrapper = repo_root.join("tools").join("agent-pool");
    let fabrica_exe = env!("CARGO_BIN_EXE_fabrica");

    // 1. Delegates `roster --json` with clean JSON stdout and deprecation notice on stderr.
    let roster_out = Command::new(&wrapper)
        .env("FABRICA_BIN", fabrica_exe)
        .args(["roster", "--repo", "acme/demo", "--count", "3", "--json"])
        .output()
        .expect("run tools/agent-pool roster --json");
    assert!(
        roster_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&roster_out.stderr)
    );
    let roster_stderr = String::from_utf8_lossy(&roster_out.stderr);
    assert!(
        roster_stderr.contains("deprecated") && roster_stderr.contains("fabrica pool"),
        "expected deprecation warning on stderr, got: {roster_stderr}"
    );
    let parsed: Value =
        serde_json::from_slice(&roster_out.stdout).expect("stdout must remain valid JSON");
    assert_eq!(parsed["repo"], "acme/demo");
    assert_eq!(parsed["agents"].as_array().unwrap().len(), 3);

    // 2. Delegates `env` with clean shell exports on stdout (safe for `eval "$(...)"`).
    let pool_dir = tempdir().unwrap();
    let alejandro_key = pool_dir.path().join("alejandro.pem");
    let readonly_key = pool_dir.path().join("readonly.pem");
    std::fs::write(&alejandro_key, "fake-key").unwrap();
    std::fs::write(&readonly_key, "fake-ro-key").unwrap();
    write_legacy_pool_json(pool_dir.path(), &alejandro_key, &readonly_key);

    let env_out = Command::new(&wrapper)
        .env("FABRICA_BIN", fabrica_exe)
        .args([
            "env",
            "--repo",
            "acme/demo",
            "--pool-dir",
            &pool_dir.path().display().to_string(),
            "--name",
            "alejandro",
        ])
        .output()
        .expect("run tools/agent-pool env");
    assert!(
        env_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&env_out.stderr)
    );
    let env_stdout = String::from_utf8_lossy(&env_out.stdout);
    assert!(env_stdout.contains("export FABRICA_AGENT_APP_ID="));
    assert!(env_stdout.contains("export FABRICA_GITHUB_READ_APP_ID="));
    assert!(!env_stdout.contains("deprecated"));

    // 3. Delegates `--help` cleanly via PATH lookup (without FABRICA_BIN).
    let bin_dir = Path::new(fabrica_exe).parent().expect("bin dir");
    let original_path = std::env::var("PATH").unwrap_or_default();
    let combined_path = format!("{}:{original_path}", bin_dir.display());
    let help_out = Command::new(&wrapper)
        .env_remove("FABRICA_BIN")
        .env("PATH", combined_path)
        .arg("--help")
        .output()
        .expect("run tools/agent-pool --help via PATH");
    assert!(help_out.status.success());
    let help_stdout = String::from_utf8_lossy(&help_out.stdout);
    assert!(help_stdout.contains("roster"));
    assert!(help_stdout.contains("provision"));
    let help_stderr = String::from_utf8_lossy(&help_out.stderr);
    assert!(help_stderr.contains("deprecated"));
}

#[test]
fn pool_status_and_mint_reject_invalid_github_api_base_url_before_signing_jwt() {
    let dir = tempdir().unwrap();
    // Deliberately write invalid PEM content so any attempt to sign a JWT would fail
    // with a PEM/JWT error instead of the URL validation error.
    let alejandro_key = dir.path().join("alejandro.pem");
    let ro_key = dir.path().join("readonly.pem");
    std::fs::write(&alejandro_key, "not-a-valid-pem").unwrap();
    std::fs::write(&ro_key, "not-a-valid-pem").unwrap();
    write_legacy_pool_json(dir.path(), &alejandro_key, &ro_key);

    let invalid_urls = [
        ("http://api.github.com", "loopback"),
        ("http://evil.example:8080", "loopback"),
        ("https://user:secret-pass@api.github.com", "credentials"),
        ("http://user:secret-pass@127.0.0.1:8080", "credentials"),
        ("not-a-url", "malformed"),
    ];

    for (bad_url, expected_fragment) in invalid_urls {
        let status_out = fabrica_bin()
            .args([
                "pool",
                "status",
                "--repo",
                "acme/demo",
                "--pool-dir",
                &dir.path().display().to_string(),
            ])
            .env("FABRICA_GITHUB_API_BASE_URL", bad_url)
            .output()
            .expect("run fabrica pool status with invalid FABRICA_GITHUB_API_BASE_URL");
        assert!(
            !status_out.status.success(),
            "expected pool status to reject '{bad_url}'"
        );
        let status_stderr = String::from_utf8_lossy(&status_out.stderr);
        assert!(
            status_stderr.contains("FABRICA_GITHUB_API_BASE_URL")
                && status_stderr.contains(expected_fragment),
            "unexpected status stderr for '{bad_url}': {status_stderr}"
        );
        assert!(
            !status_stderr.contains("secret-pass"),
            "status stderr must not leak embedded credentials: {status_stderr}"
        );

        let mint_out = fabrica_bin()
            .args([
                "pool",
                "mint",
                "--name",
                "alejandro",
                "--repo",
                "acme/demo",
                "--pool-dir",
                &dir.path().display().to_string(),
            ])
            .env("FABRICA_GITHUB_API_BASE_URL", bad_url)
            .output()
            .expect("run fabrica pool mint with invalid FABRICA_GITHUB_API_BASE_URL");
        assert!(
            !mint_out.status.success(),
            "expected pool mint to reject '{bad_url}'"
        );
        let mint_stderr = String::from_utf8_lossy(&mint_out.stderr);
        assert!(
            mint_stderr.contains("FABRICA_GITHUB_API_BASE_URL")
                && mint_stderr.contains(expected_fragment),
            "unexpected mint stderr for '{bad_url}': {mint_stderr}"
        );
        assert!(
            !mint_stderr.contains("secret-pass"),
            "mint stderr must not leak embedded credentials: {mint_stderr}"
        );
    }
}

#[test]
fn pool_env_omits_telemetry_by_default_and_emits_from_pool_json_env_and_flags() {
    let dir = tempdir().unwrap();
    let alejandro_key = dir.path().join("alejandro.pem");
    let ro_key = dir.path().join("readonly.pem");
    std::fs::write(&alejandro_key, "dummy").unwrap();
    std::fs::write(&ro_key, "dummy").unwrap();
    write_legacy_pool_json(dir.path(), &alejandro_key, &ro_key);

    // 1. Default stateless behavior: omits FABRICA_TELEMETRY_* in both shell and dotenv.
    for format in ["shell", "dotenv"] {
        let single = fabrica_bin()
            .args([
                "pool",
                "env",
                "--repo",
                "acme/demo",
                "--pool-dir",
                &dir.path().display().to_string(),
                "--name",
                "alejandro",
                "--format",
                format,
            ])
            .env_remove("FABRICA_TELEMETRY_API_URL")
            .env_remove("FABRICA_TELEMETRY_INGEST_TOKEN")
            .output()
            .expect("run fabrica pool env default");
        assert!(single.status.success());
        let stdout = String::from_utf8_lossy(&single.stdout);
        assert!(
            !stdout.contains("FABRICA_TELEMETRY_"),
            "default {format} single-agent output should omit telemetry vars: {stdout}"
        );

        let full = fabrica_bin()
            .args([
                "pool",
                "env",
                "--repo",
                "acme/demo",
                "--pool-dir",
                &dir.path().display().to_string(),
                "--format",
                format,
            ])
            .env_remove("FABRICA_TELEMETRY_API_URL")
            .env_remove("FABRICA_TELEMETRY_INGEST_TOKEN")
            .output()
            .expect("run fabrica pool env full default");
        assert!(full.status.success());
        let full_stdout = String::from_utf8_lossy(&full.stdout);
        assert!(
            !full_stdout.contains("FABRICA_TELEMETRY_"),
            "default {format} full-pool output should omit telemetry vars: {full_stdout}"
        );
    }

    // 2. Local pool.json telemetry configuration emits both vars in shell and dotenv.
    let pool_with_telemetry = serde_json::json!({
        "version": 1,
        "repo": "acme/demo",
        "read_only_app": {
            "display_name": "Read-only",
            "slug_key": "readonly",
            "app_id": "10001",
            "app_slug": "acme-agent-readonly",
            "app_name": "acme-agent-readonly",
            "bot_login": "acme-agent-readonly[bot]",
            "key_file": ro_key.display().to_string(),
            "html_url": "https://github.com/apps/acme-agent-readonly",
            "created_at": "2026-12-11T00:00:00.000Z"
        },
        "agents": {
            "alejandro": {
                "letter": "A",
                "display_name": "Alejandro",
                "slug_key": "alejandro",
                "gender": "M",
                "app_id": "20001",
                "app_slug": "acme-agent-alejandro",
                "app_name": "acme-agent-alejandro",
                "bot_login": "acme-agent-alejandro[bot]",
                "key_file": alejandro_key.display().to_string(),
                "html_url": "https://github.com/apps/acme-agent-alejandro",
                "created_at": "2026-12-11T00:00:00.000Z"
            }
        },
        "telemetry": {
            "api_url": "http://127.0.0.1:8080",
            "ingest_token": "pool-json-token-123"
        }
    });
    std::fs::write(
        dir.path().join("pool.json"),
        serde_json::to_string_pretty(&pool_with_telemetry).unwrap(),
    )
    .unwrap();

    let shell_from_pool = fabrica_bin()
        .args([
            "pool",
            "env",
            "--repo",
            "acme/demo",
            "--pool-dir",
            &dir.path().display().to_string(),
            "--name",
            "alejandro",
            "--format",
            "shell",
        ])
        .env_remove("FABRICA_TELEMETRY_API_URL")
        .env_remove("FABRICA_TELEMETRY_INGEST_TOKEN")
        .output()
        .expect("run fabrica pool env shell from pool.json");
    assert!(shell_from_pool.status.success());
    let shell_stdout = String::from_utf8_lossy(&shell_from_pool.stdout);
    assert!(shell_stdout.contains("export FABRICA_TELEMETRY_API_URL='http://127.0.0.1:8080'\n"));
    assert!(shell_stdout.contains("export FABRICA_TELEMETRY_INGEST_TOKEN='pool-json-token-123'\n"));
    assert!(shell_stdout.ends_with("unset GH_TOKEN\n"));

    let dotenv_from_pool = fabrica_bin()
        .args([
            "pool",
            "env",
            "--repo",
            "acme/demo",
            "--pool-dir",
            &dir.path().display().to_string(),
            "--format",
            "dotenv",
        ])
        .env_remove("FABRICA_TELEMETRY_API_URL")
        .env_remove("FABRICA_TELEMETRY_INGEST_TOKEN")
        .output()
        .expect("run fabrica pool env dotenv from pool.json");
    assert!(dotenv_from_pool.status.success());
    let dotenv_stdout = String::from_utf8_lossy(&dotenv_from_pool.stdout);
    assert!(dotenv_stdout.contains("FABRICA_TELEMETRY_API_URL=http://127.0.0.1:8080\n"));
    assert!(dotenv_stdout.contains("FABRICA_TELEMETRY_INGEST_TOKEN=pool-json-token-123\n"));

    // 3. Operator env overrides pool.json; CLI flags override operator env.
    let env_override = fabrica_bin()
        .args([
            "pool",
            "env",
            "--repo",
            "acme/demo",
            "--pool-dir",
            &dir.path().display().to_string(),
            "--name",
            "alejandro",
            "--format",
            "dotenv",
        ])
        .env("FABRICA_TELEMETRY_API_URL", "http://127.0.0.1:9090")
        .env("FABRICA_TELEMETRY_INGEST_TOKEN", "env-token-456")
        .output()
        .expect("run fabrica pool env with env override");
    assert!(env_override.status.success());
    let env_stdout = String::from_utf8_lossy(&env_override.stdout);
    assert!(env_stdout.contains("FABRICA_TELEMETRY_API_URL=http://127.0.0.1:9090\n"));
    assert!(env_stdout.contains("FABRICA_TELEMETRY_INGEST_TOKEN=env-token-456\n"));

    let cli_override = fabrica_bin()
        .args([
            "pool",
            "env",
            "--repo",
            "acme/demo",
            "--pool-dir",
            &dir.path().display().to_string(),
            "--name",
            "alejandro",
            "--format",
            "dotenv",
            "--telemetry-api-url",
            "https://telemetry.internal.example",
            "--telemetry-ingest-token",
            "cli-token-789",
        ])
        .env("FABRICA_TELEMETRY_API_URL", "http://127.0.0.1:9090")
        .env("FABRICA_TELEMETRY_INGEST_TOKEN", "env-token-456")
        .output()
        .expect("run fabrica pool env with cli override");
    assert!(cli_override.status.success());
    let cli_stdout = String::from_utf8_lossy(&cli_override.stdout);
    assert!(cli_stdout.contains("FABRICA_TELEMETRY_API_URL=https://telemetry.internal.example\n"));
    assert!(cli_stdout.contains("FABRICA_TELEMETRY_INGEST_TOKEN=cli-token-789\n"));

    // 4. --no-telemetry suppresses emission even when pool.json and operator env are configured.
    let suppressed = fabrica_bin()
        .args([
            "pool",
            "env",
            "--repo",
            "acme/demo",
            "--pool-dir",
            &dir.path().display().to_string(),
            "--name",
            "alejandro",
            "--format",
            "shell",
            "--no-telemetry",
        ])
        .env("FABRICA_TELEMETRY_API_URL", "http://127.0.0.1:9090")
        .env("FABRICA_TELEMETRY_INGEST_TOKEN", "env-token-456")
        .output()
        .expect("run fabrica pool env --no-telemetry");
    assert!(suppressed.status.success());
    let suppressed_stdout = String::from_utf8_lossy(&suppressed.stdout);
    assert!(!suppressed_stdout.contains("FABRICA_TELEMETRY_"));
}

#[test]
fn pool_env_shell_round_trips_telemetry_token_metacharacters_without_execution() {
    let dir = tempdir().unwrap();
    let sentinel = dir.path().join("injected-telemetry.sentinel");
    let alejandro_key = dir.path().join("alejandro.pem");
    let ro_key = dir.path().join("readonly.pem");
    std::fs::write(&alejandro_key, "dummy").unwrap();
    std::fs::write(&ro_key, "dummy").unwrap();
    write_legacy_pool_json(dir.path(), &alejandro_key, &ro_key);

    let tricky_token = "tok 'quote' \"dq\" \\bs $VAR $(touch injected-telemetry.sentinel) `touch injected-telemetry.sentinel`";

    // Single-agent shell eval round-trip
    let single_out = fabrica_bin()
        .args([
            "pool",
            "env",
            "--repo",
            "acme/demo",
            "--pool-dir",
            &dir.path().display().to_string(),
            "--name",
            "alejandro",
            "--format",
            "shell",
        ])
        .env("FABRICA_TELEMETRY_API_URL", "http://127.0.0.1:8080")
        .env("FABRICA_TELEMETRY_INGEST_TOKEN", tricky_token)
        .output()
        .expect("run fabrica pool env shell with metacharacter token");
    assert!(
        single_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&single_out.stderr)
    );
    let single_exports = String::from_utf8(single_out.stdout).unwrap();

    let single_capture = dir.path().join("telemetry_single_capture");
    std::fs::create_dir(&single_capture).unwrap();
    let sh_single = Command::new("sh")
        .current_dir(dir.path())
        .arg("-c")
        .arg(
            r#"
set -eu
eval "$EXPORTS"
printf '%s' "$FABRICA_TELEMETRY_API_URL" > "$OUT_DIR/api_url"
printf '%s' "$FABRICA_TELEMETRY_INGEST_TOKEN" > "$OUT_DIR/ingest_token"
"#,
        )
        .env("EXPORTS", &single_exports)
        .env("OUT_DIR", &single_capture)
        .env("VAR", "EXPANDED")
        .output()
        .expect("run sh eval for telemetry single-agent exports");
    assert!(
        sh_single.status.success(),
        "sh eval failed: {}",
        String::from_utf8_lossy(&sh_single.stderr)
    );
    assert!(
        !sentinel.exists(),
        "telemetry token eval executed injected command"
    );
    assert_eq!(
        std::fs::read_to_string(single_capture.join("api_url")).unwrap(),
        "http://127.0.0.1:8080"
    );
    assert_eq!(
        std::fs::read_to_string(single_capture.join("ingest_token")).unwrap(),
        tricky_token
    );

    // Full-pool shell eval round-trip
    let full_out = fabrica_bin()
        .args([
            "pool",
            "env",
            "--repo",
            "acme/demo",
            "--pool-dir",
            &dir.path().display().to_string(),
            "--format",
            "shell",
        ])
        .env("FABRICA_TELEMETRY_API_URL", "http://127.0.0.1:8080")
        .env("FABRICA_TELEMETRY_INGEST_TOKEN", tricky_token)
        .output()
        .expect("run fabrica pool env full shell with metacharacter token");
    assert!(full_out.status.success());
    let full_exports = String::from_utf8(full_out.stdout).unwrap();

    let full_capture = dir.path().join("telemetry_full_capture");
    std::fs::create_dir(&full_capture).unwrap();
    let sh_full = Command::new("sh")
        .current_dir(dir.path())
        .arg("-c")
        .arg(
            r#"
set -eu
fabrica() {
    printf '%s' "$FABRICA_TELEMETRY_API_URL" > "$OUT_DIR/api_url"
    printf '%s' "$FABRICA_TELEMETRY_INGEST_TOKEN" > "$OUT_DIR/ingest_token"
}
eval "$EXPORTS"
"#,
        )
        .env("EXPORTS", &full_exports)
        .env("OUT_DIR", &full_capture)
        .env("VAR", "EXPANDED")
        .output()
        .expect("run sh eval for telemetry full-pool exports");
    assert!(sh_full.status.success());
    assert!(
        !sentinel.exists(),
        "full-pool telemetry token eval executed injected command"
    );
    assert_eq!(
        std::fs::read_to_string(full_capture.join("api_url")).unwrap(),
        "http://127.0.0.1:8080"
    );
    assert_eq!(
        std::fs::read_to_string(full_capture.join("ingest_token")).unwrap(),
        tricky_token
    );
}

#[test]
fn pool_status_and_env_errors_never_leak_telemetry_ingest_token() {
    let dir = tempdir().unwrap();
    let alejandro_key = dir.path().join("alejandro.pem");
    let ro_key = dir.path().join("readonly.pem");
    generate_test_rsa_pem(&alejandro_key);
    generate_test_rsa_pem(&ro_key);

    let secret_token = "super-secret-telemetry-ingest-token-98765";
    let pool_json = serde_json::json!({
        "version": 1,
        "repo": "acme/demo",
        "read_only_app": {
            "display_name": "Read-only",
            "slug_key": "readonly",
            "app_id": "10001",
            "app_slug": "acme-agent-readonly",
            "app_name": "acme-agent-readonly",
            "bot_login": "acme-agent-readonly[bot]",
            "key_file": ro_key.display().to_string(),
            "html_url": "https://github.com/apps/acme-agent-readonly",
            "created_at": "2026-12-11T00:00:00.000Z"
        },
        "agents": {
            "alejandro": {
                "letter": "A",
                "display_name": "Alejandro",
                "slug_key": "alejandro",
                "gender": "M",
                "app_id": "20001",
                "app_slug": "acme-agent-alejandro",
                "app_name": "acme-agent-alejandro",
                "bot_login": "acme-agent-alejandro[bot]",
                "key_file": alejandro_key.display().to_string(),
                "html_url": "https://github.com/apps/acme-agent-alejandro",
                "created_at": "2026-12-11T00:00:00.000Z"
            }
        },
        "telemetry": {
            "api_url": "http://127.0.0.1:8080",
            "ingest_token": secret_token
        }
    });
    std::fs::write(
        dir.path().join("pool.json"),
        serde_json::to_string_pretty(&pool_json).unwrap(),
    )
    .unwrap();

    // 1. `pool status --json` and text output report telemetry status without leaking the token.
    let mock_responses = || {
        vec![
            (
                "GET /app ",
                200,
                r#"{"id":20001,"slug":"acme-agent-alejandro","name":"acme-agent-alejandro"}"#,
            ),
            (
                "GET /repos/acme/demo/installation ",
                200,
                r#"{"id":901,"permissions":{"metadata":"read","contents":"write","issues":"write","pull_requests":"write","actions":"write"}}"#,
            ),
            (
                "GET /app ",
                200,
                r#"{"id":10001,"slug":"acme-agent-readonly","name":"acme-agent-readonly"}"#,
            ),
            (
                "GET /repos/acme/demo/installation ",
                200,
                r#"{"id":902,"permissions":{"metadata":"read","contents":"read","issues":"read","pull_requests":"read","actions":"read","checks":"read"}}"#,
            ),
        ]
    };

    let (base_url, server) = spawn_mock_github(mock_responses());
    let status_json_out = fabrica_bin()
        .args([
            "pool",
            "status",
            "--repo",
            "acme/demo",
            "--pool-dir",
            &dir.path().display().to_string(),
            "--json",
        ])
        .env("FABRICA_GITHUB_API_BASE_URL", &base_url)
        .output()
        .expect("run fabrica pool status --json");
    server.join().unwrap();
    assert!(status_json_out.status.success());
    let json_stdout = String::from_utf8_lossy(&status_json_out.stdout);
    let json_stderr = String::from_utf8_lossy(&status_json_out.stderr);
    assert!(!json_stdout.contains(secret_token));
    assert!(!json_stderr.contains(secret_token));
    let parsed: Value = serde_json::from_str(&json_stdout).unwrap();
    assert_eq!(parsed["telemetry"]["api_url"], "http://127.0.0.1:8080");
    assert_eq!(parsed["telemetry"]["ingest_token_configured"], true);

    let (base_url, server) = spawn_mock_github(mock_responses());
    let status_text_out = fabrica_bin()
        .args([
            "pool",
            "status",
            "--repo",
            "acme/demo",
            "--pool-dir",
            &dir.path().display().to_string(),
        ])
        .env("FABRICA_GITHUB_API_BASE_URL", &base_url)
        .output()
        .expect("run fabrica pool status text");
    server.join().unwrap();
    assert!(status_text_out.status.success());
    let text_stdout = String::from_utf8_lossy(&status_text_out.stdout);
    let text_stderr = String::from_utf8_lossy(&status_text_out.stderr);
    assert!(text_stdout.contains("[WARN]"));
    assert!(text_stdout.contains("statuses: read missing"));
    assert!(text_stdout.contains("checks: write missing"));
    assert!(!text_stdout.contains(secret_token));
    assert!(!text_stderr.contains(secret_token));
    assert!(
        text_stdout.contains("Telemetry API: http://127.0.0.1:8080 (ingest token: configured)")
    );

    let config = dir.path().join("checks.yml");
    std::fs::write(
        &config,
        "version: 1\nchecks:\n  github_check_runs: {mode: enforce}\n",
    )
    .unwrap();
    let (base_url, server) = spawn_mock_github(mock_responses());
    let enforced = fabrica_bin()
        .args(["pool", "status", "--repo", "acme/demo", "--pool-dir"])
        .arg(dir.path())
        .arg("--config")
        .arg(config)
        .arg("--json")
        .env("FABRICA_GITHUB_API_BASE_URL", &base_url)
        .output()
        .unwrap();
    server.join().unwrap();
    assert_eq!(enforced.status.code(), Some(1));
    let report: Value = serde_json::from_slice(&enforced.stdout).unwrap();
    assert_eq!(report["agents"][0]["ok"], false);
    assert_eq!(report["read_only_app"]["ok"], true);

    // 2. `pool env` redacts the ingest token if an error message would otherwise echo it.
    let bad_env = fabrica_bin()
        .args([
            "pool",
            "env",
            "--repo",
            "acme/demo",
            "--pool-dir",
            &dir.path().display().to_string(),
            "--name",
            secret_token,
        ])
        .output()
        .expect("run fabrica pool env with unknown agent matching secret");
    assert!(!bad_env.status.success());
    let bad_stderr = String::from_utf8_lossy(&bad_env.stderr);
    assert!(
        !bad_stderr.contains(secret_token),
        "pool env stderr must redact ingest token: {bad_stderr}"
    );
}

#[test]
fn pool_status_does_not_inherit_unrelated_checkout_config() {
    let pool_dir = tempdir().unwrap();
    let alejandro_key = pool_dir.path().join("alejandro.pem");
    let ro_key = pool_dir.path().join("readonly.pem");
    generate_test_rsa_pem(&alejandro_key);
    generate_test_rsa_pem(&ro_key);
    write_legacy_pool_json(pool_dir.path(), &alejandro_key, &ro_key);

    let checkout_dir = tempdir().unwrap();
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(checkout_dir.path())
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .args([
                "remote",
                "add",
                "origin",
                "https://github.com/other/repo.git",
            ])
            .current_dir(checkout_dir.path())
            .status()
            .unwrap()
            .success()
    );
    std::fs::create_dir_all(checkout_dir.path().join(".fabrica")).unwrap();
    std::fs::write(
        checkout_dir.path().join(".fabrica/config.yml"),
        "version: 1\nchecks:\n  github_check_runs:\n    mode: enforce\n",
    )
    .unwrap();

    // 1. Targeting a different --repo without --config must ignore cwd's `mode: enforce`
    // and fall back to the built-in `auto` default.
    let (base_url, server) = mock_pool_status();
    let unrelated = fabrica_bin()
        .args(["pool", "status", "--repo", "acme/demo", "--pool-dir"])
        .arg(pool_dir.path())
        .arg("--json")
        .current_dir(checkout_dir.path())
        .env("FABRICA_GITHUB_API_BASE_URL", &base_url)
        .output()
        .expect("run fabrica pool status from unrelated checkout");
    server.join().unwrap();
    assert!(
        unrelated.status.success(),
        "expected unrelated checkout's enforce mode to be ignored; stderr: {}",
        String::from_utf8_lossy(&unrelated.stderr)
    );
    let report: Value = serde_json::from_slice(&unrelated.stdout).unwrap();
    assert_eq!(report["ok"], true);
    assert_eq!(report["agents"][0]["ok"], true);
    assert_eq!(report["agents"][0]["checks_write"], false);
    assert!(
        report["agents"][0]["detail"]
            .as_str()
            .unwrap()
            .contains("checks: write missing")
    );

    // 2. When cwd's origin matches --repo (case-insensitively) and --config is omitted,
    // cwd's `.fabrica/config.yml` (`mode: enforce`) is applied.
    assert!(
        Command::new("git")
            .args([
                "remote",
                "set-url",
                "origin",
                "https://github.com/ACME/DEMO.git",
            ])
            .current_dir(checkout_dir.path())
            .status()
            .unwrap()
            .success()
    );
    let (base_url, server) = mock_pool_status();
    let matching = fabrica_bin()
        .args(["pool", "status", "--repo", "acme/demo", "--pool-dir"])
        .arg(pool_dir.path())
        .arg("--json")
        .current_dir(checkout_dir.path())
        .env("FABRICA_GITHUB_API_BASE_URL", &base_url)
        .output()
        .expect("run fabrica pool status from matching checkout");
    server.join().unwrap();
    assert_eq!(matching.status.code(), Some(1));
    let matching_report: Value = serde_json::from_slice(&matching.stdout).unwrap();
    assert_eq!(matching_report["ok"], false);
    assert_eq!(matching_report["agents"][0]["ok"], false);
    assert_eq!(matching_report["read_only_app"]["ok"], true);
}
