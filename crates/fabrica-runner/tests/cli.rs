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

#[cfg(unix)]
fn install_fake_cli_tools(
    bin_dir: &std::path::Path,
    blocked_by_supported: bool,
    log_path: &std::path::Path,
) {
    use std::os::unix::fs::PermissionsExt;

    let fake_copilot = bin_dir.join("copilot");
    std::fs::write(
        &fake_copilot,
        "#!/usr/bin/env bash\n\
if [[ \"${1:-}\" == \"--version\" ]]; then\n\
  echo \"1.0.100\"\n\
  exit 0\n\
fi\n\
cat <<'EOF'\n\
  --add-dir <directory>\n\
  --allow-tool [<tools>...]\n\
  --deny-tool [<tools>...]\n\
  --disable-builtin-mcps\n\
  --no-custom-instructions\n\
  --output-format <format>\n\
  --sandbox\n\
  --secret-env-vars [<vars>...]\n\
  --sync-session[=<on|off>]\n\
  --usage-output-file <file>\n\
EOF\n",
    )
    .unwrap();
    std::fs::set_permissions(&fake_copilot, std::fs::Permissions::from_mode(0o755)).unwrap();

    let graphql_probe_resp = if blocked_by_supported {
        r#"{"data":{"repository":{"owner":{"__typename":"Organization"},"issues":{"nodes":[{"blockedBy":{"totalCount":0}}]}}}}"#
    } else {
        r#"{"errors":[{"type":"undefinedField","path":["query","repository","issues","nodes","blockedBy"],"message":"Field 'blockedBy' doesn't exist on type 'Issue'"}]}"#
    };

    let backlog_body = r"| # | Work item | Subsystems | Owner | Outcome | Prerequisite |\n|---|-----------|------------|-------|---------|--------------|\n| 10 | #10 Base | `backlog` | | Ready for implementation | None |\n| 11 | #11 Child | `backlog` | | Blocked on prerequisites | #10 |\n";
    let empty_bb =
        r#"{"totalCount":0,"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[]}"#;
    let batch_states_resp = format!(
        r#"{{"data":{{"repository":{{"i10":{{"__typename":"Issue","state":"OPEN","stateReason":null,"blockedBy":{empty_bb}}},"i11":{{"__typename":"Issue","state":"OPEN","stateReason":null,"blockedBy":{empty_bb}}}}}}}}}"#
    );
    let payload = fabrica_core::governance::build_default_branch_ruleset(
        &fabrica_core::config::FabricaConfig::default(),
        &fabrica_core::governance::RulesetOptions::default(),
    )
    .unwrap();
    let rules = &payload.as_json()["rules"];

    let gh_script = format!(
        r#"#!/usr/bin/env bash
set -euo pipefail
if [[ "${{1:-}}" == "--version" ]]; then
  echo "gh version 2.65.0 (2026-01-01)"
  exit 0
fi
BODY_DATA=""
PREV=""
for arg in "$@"; do
  if [[ "$PREV" == "--input" ]]; then
    if [[ "$arg" == "-" ]]; then
      BODY_DATA="$(cat || true)"
    elif [[ -f "$arg" ]]; then
      BODY_DATA="$(cat "$arg" || true)"
    fi
  fi
  PREV="$arg"
done
echo "$* || $BODY_DATA" >> "{log_file}"
ARGS="$*"
hdr() {{
  printf 'HTTP/2.0 %s\r\nDate: Tue, 15 Dec 2026 11:00:00 GMT\r\n\r\n' "$1"
}}
if [[ "$ARGS" == *"/user"* ]]; then
  if [[ -n "${{TEST_NO_AUTH:-}}" ]]; then echo 'private-auth-error' >&2; exit 1; fi
  hdr "200 OK"
  cat <<'JSON'
{{"login":"agent-alpha","type":"User"}}
JSON
elif [[ "$ARGS" == *"/graphql"* ]]; then
  hdr "200 OK"
  if [[ "$BODY_DATA" == *"isPinned"* ]]; then
    printf '{{"data":{{"repository":{{"issue":{{"isPinned":true}}}}}}}}'
  elif [[ "$BODY_DATA" == *"issueOrPullRequest"* ]]; then
    cat <<'JSON'
{batch_states_resp}
JSON
  else
    cat <<'JSON'
{graphql_probe_resp}
JSON
  fi
elif [[ "$ARGS" == *"/dependencies/blocked_by"* ]]; then
  hdr "201 Created"
  printf '{{}}'
elif [[ "$ARGS" == *"/repos/acme/demo/issues/10"* ]]; then
  hdr "200 OK"
  cat <<'JSON'
{{"id":90010,"number":10,"title":"Base","state":"open","labels":[],"assignees":[]}}
JSON
elif [[ "$ARGS" == *"/repos/acme/demo/issues/7"* ]]; then
  hdr "200 OK"
  cat <<'JSON'
{{"id":90007,"number":7,"title":"Backlog","body":"{backlog_body}","state":"open","labels":[],"assignees":[]}}
JSON
elif [[ "$ARGS" == *"/repos/acme/demo/issues/8"* ]]; then
  hdr "200 OK"
  cat <<'JSON'
{{"id":90008,"number":8,"title":"Configured backlog","body":"{backlog_body}","state":"open","labels":[],"assignees":[]}}
JSON
elif [[ "$ARGS" == *"/repos/acme/demo/issues"* ]]; then
  hdr "200 OK"
  if [[ -n "${{TEST_FRESH:-}}" ]]; then echo '[]'; exit 0; fi
  cat <<'JSON'
[{{"number":7,"title":"Backlog","state":"open","labels":[],"assignees":[]}}]
JSON
elif [[ "$ARGS" == *"/rules/branches/trunk?"* ]]; then
  case "${{TEST_RULES:-}}" in
    plan) hdr "403 Forbidden"; echo '{{"message":"Upgrade to GitHub Pro"}}'; exit 1 ;;
    empty) hdr "200 OK"; echo '[]' ;;
    weak) hdr "200 OK"; echo '[{{"type":"deletion"}}]' ;;
    *) hdr "200 OK"; echo '{rules}' ;;
  esac
elif [[ "$ARGS" == *"/rulesets?includes_parents=true"* ]]; then
  if [[ "${{TEST_RULES:-}}" == "denied" ]]; then
    hdr "403 Forbidden"; echo '{{}}'; exit 1
  fi
  hdr "200 OK"
  echo '[{{"id":1,"name":"org","source_type":"Organization","target":"branch","enforcement":"active"}},{{"id":2,"name":"local","source_type":"Repository","target":"branch","enforcement":"active"}}]'
elif [[ "$ARGS" == *"/rulesets/1?"* ]]; then
  hdr "404 Not Found"; echo '{{}}'; exit 1
elif [[ "$ARGS" == *"/rulesets/2?"* ]]; then
  hdr "200 OK"
  actors=""
  if [[ "${{TEST_RULES:-}}" == "bypass" ]]; then
    actors=',"bypass_actors":[{{"actor_type":"Integration","actor_id":101}}]'
  fi
  echo '{{"id":2,"name":"local","source_type":"Repository","target":"branch","enforcement":"active","conditions":{{"ref_name":{{"include":["~DEFAULT_BRANCH"]}}}},"rules":[]'"$actors"'}}'
elif [[ "$ARGS" == *"/apps/peer"* ]]; then
  hdr "200 OK"; echo '{{"id":101}}'
elif [[ "$ARGS" == *"/rulesets?includes_parents=false"* ]]; then
  hdr "200 OK"
  if [[ -n "${{TEST_EXISTING:-}}" ]]; then
    echo '[{{"id":42,"name":"fabrica-default-branch","source_type":"Repository","target":"branch","enforcement":"active"}}]'
  else
    echo '[]'
  fi
elif [[ "$ARGS" == *"/rulesets"* ]]; then
  hdr "${{TEST_WRITE_STATUS:-200}} response"; echo '{{}}'
  if [[ -n "${{TEST_WRITE_STATUS:-}}" ]]; then exit 1; fi
elif [[ "$ARGS" == *"/labels"* ]]; then
  hdr "200 OK"; echo '[]'
elif [[ "$ARGS" == *"/repos/acme/demo"* ]]; then
  hdr "200 OK"
  if [[ -n "${{TEST_RENAMED:-}}" ]]; then
    echo '{{"full_name":"other/demo","default_branch":"trunk","has_issues":true}}'; exit 0
  fi
  cat <<'JSON'
{{"full_name":"acme/demo","default_branch":"trunk","has_issues":true,"owner":{{"type":"Organization"}}}}
JSON
else
  hdr "200 OK"
  printf '{{}}'
fi
"#,
        log_file = log_path.display(),
        batch_states_resp = batch_states_resp,
        graphql_probe_resp = graphql_probe_resp,
        backlog_body = backlog_body,
    );

    let fake_gh = bin_dir.join("gh");
    std::fs::write(&fake_gh, gh_script).unwrap();
    std::fs::set_permissions(&fake_gh, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[cfg(unix)]
mod onboard {
    use super::*;
    use std::fs;
    use std::io::Write;
    use std::path::Path;
    use std::process::Stdio;

    fn git(root: &Path, args: &[&str]) -> Vec<u8> {
        let out = Command::new("git")
            .current_dir(root)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success());
        out.stdout
    }

    fn checkout(dir: &Path) -> Command {
        install_fake_cli_tools(dir, true, &dir.join("calls"));
        let root = dir.join("repo");
        fs::create_dir_all(root.join("src")).unwrap();
        git(&root, &["init", "-q"]);
        git(
            &root,
            &["remote", "add", "origin", "git@github.com:acme/demo.git"],
        );
        fs::write(root.join("notes"), "staged").unwrap();
        git(&root, &["add", "notes"]);
        fs::write(root.join("notes"), "unrelated edit").unwrap();
        let mut cmd = fabrica_bin();
        cmd.arg("onboard")
            .current_dir(root.join("src"))
            .env_clear()
            .env(
                "PATH",
                format!("{}:{}", dir.display(), std::env::var("PATH").unwrap()),
            )
            .env("HOME", dir)
            .env("TMPDIR", dir)
            .env("XDG_CONFIG_HOME", dir)
            .env("GH_TOKEN", "synthetic-operator-secret");
        cmd
    }

    fn run(cmd: &mut Command, input: &str, success: bool) -> String {
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(out.status.success(), success, "{text}");
        assert!(!text.contains("synthetic-operator-secret"));
        text
    }

    #[test]
    fn fresh_preview_is_repeatable_and_does_not_touch_checkout_or_github() {
        let dir = tempdir().unwrap();
        let mut cmd = checkout(dir.path());
        cmd.arg("--stdin")
            .env("TEST_FRESH", "1")
            .env("TEST_RULES", "empty");
        let root = dir.path().join("repo");
        let before = git(&root, &["status", "--porcelain"]);
        let answers = "yes\ncargo test\n@acme/team\n";
        let text = run(&mut cmd, answers, true);
        assert_eq!(text, run(&mut cmd, answers, true));
        for expected in [
            "Preview only",
            "acme/demo",
            "trunk",
            "@agent-alpha",
            "Local files",
            "create .fabrica/config.yml",
            "create .github/ISSUE_TEMPLATE/work-item.yml",
            "GitHub changes",
            "create label: needs-review",
            "create and pin",
            "Pending operator steps",
            "@acme/team",
            "activate",
            "at least 2",
            "not verified",
        ] {
            assert!(text.contains(expected), "{expected}: {text}");
        }
        assert_eq!(before, git(&root, &["status", "--porcelain"]));
        assert_eq!(
            fs::read_to_string(root.join("notes")).unwrap(),
            "unrelated edit"
        );
        assert_eq!(git(&root, &["show", ":notes"]), b"staged");
        assert!(!dir.path().join("fabrica").exists());
        let calls = fs::read_to_string(dir.path().join("calls")).unwrap();
        assert!(
            calls
                .lines()
                .all(|line| line.starts_with("api --include --method GET "))
        );
        assert!(calls.contains("/rules/branches/trunk?"));
    }

    #[test]
    fn existing_decisions_and_pool_are_inspected_not_requested_again() {
        let dir = tempdir().unwrap();
        let mut cmd = checkout(dir.path());
        cmd.arg("--stdin");
        let root = dir.path().join("repo");
        fs::create_dir(root.join(".fabrica")).unwrap();
        fs::create_dir(root.join(".github")).unwrap();
        let config = "version: 1\nrepo: acme/demo\nbacklog:\n  issue: 8\nchecks:\n  local_command: 'never-run-me'\nmerge:\n  require_human_paths: [.github/CODEOWNERS]\nreview:\n  required_approvals: 2\n";
        fs::write(root.join(".fabrica/config.yml"), config).unwrap();
        fs::write(
            root.join(".github/CODEOWNERS"),
            "/.github/CODEOWNERS @acme/team\n",
        )
        .unwrap();
        let pool = dir.path().join("fabrica/pools/shared");
        fs::create_dir_all(&pool).unwrap();
        fs::write(pool.join("pool.json"), r#"{"agents":{"a":{"display_name":"A","slug_key":"a","app_id":"1","app_slug":"a","app_name":"a","bot_login":"a[bot]","key_file":"private-path","html_url":"","created_at":"2026-12-01T00:00:00Z"}}}"#).unwrap();
        let text = run(&mut cmd, "y\n", true);
        for expected in [
            "preserve .fabrica/config.yml",
            "preserve Backlog Issue #8",
            "structural coverage",
            "shared pool: 1",
            "read-only App missing",
            "at least 3",
        ] {
            assert!(text.contains(expected), "{expected}: {text}");
        }
        assert!(!text.contains("private-path") && !text.contains("never-run-me"));
        assert_eq!(
            fs::read_to_string(root.join(".fabrica/config.yml")).unwrap(),
            config
        );
        let calls = fs::read_to_string(dir.path().join("calls")).unwrap();
        assert!(calls.contains("/issues/8") && !calls.contains("/issues?"));
        assert!(calls.lines().all(|line| line.contains("--method GET ")
            || (line.contains("POST /graphql")
                && line.contains("isPinned")
                && !line.contains("mutation"))));
    }

    #[test]
    fn missing_authentication_and_renamed_repositories_stop_before_confirmation() {
        let dir = tempdir().unwrap();
        let mut cmd = checkout(dir.path());
        cmd.arg("--stdin").env("TEST_NO_AUTH", "1");
        let text = run(&mut cmd, "", false);
        assert!(text.contains("gh authentication") && !text.contains("private-auth-error"));
        cmd.env_remove("TEST_NO_AUTH").env("TEST_RENAMED", "1");
        let text = run(&mut cmd, "", false);
        assert!(text.contains("differs from origin") && !text.contains("Preview this target"));
    }

    #[test]
    fn confirmation_is_required_and_eof_never_accepts_defaults() {
        let dir = tempdir().unwrap();
        let mut cmd = checkout(dir.path());
        assert!(run(&mut cmd, "", false).contains("terminal"));
        assert!(!dir.path().join("calls").exists());
        cmd.arg("--stdin");
        assert!(run(&mut cmd, "no\n", false).contains("cancelled"));
        assert!(run(&mut cmd, "", false).contains("input ended"));
        assert!(
            !fs::read_to_string(dir.path().join("calls"))
                .unwrap()
                .contains("/labels")
        );
    }

    #[test]
    fn ambiguous_or_conflicting_targets_fail_without_exposing_urls_or_calling_gh() {
        let dir = tempdir().unwrap();
        let mut cmd = checkout(dir.path());
        cmd.arg("--stdin").env("FABRICA_REPO", "other/repo");
        assert!(run(&mut cmd, "", false).contains("FABRICA_REPO"));
        cmd.env_remove("FABRICA_REPO");
        git(
            &dir.path().join("repo"),
            &[
                "remote",
                "set-url",
                "--add",
                "origin",
                "https://private-url-value@github.com/other/repo.git",
            ],
        );
        let text = run(&mut cmd, "", false);
        assert!(text.contains("origin") && !text.contains("private-url-value"));
        assert!(!dir.path().join("calls").exists());
    }
}

#[cfg(unix)]
#[test]
fn rulesets_audit_enforces_active_rules_but_allows_limited_visibility_and_offline() {
    let dir = tempdir().unwrap();
    let log = dir.path().join("calls");
    install_fake_cli_tools(dir.path(), true, &log);
    let cfg = dir.path().join("config.yml");
    std::fs::write(
        &cfg,
        "version: 1\nrepo: acme/demo\nbacklog:\n  dependency_source: table\nagents:\n  trusted_logins: ['peer[bot]']\n",
    )
    .unwrap();
    let path = format!(
        "{}:{}",
        dir.path().display(),
        std::env::var("PATH").unwrap()
    );
    let preflight = |command: &str| {
        let mut cmd = fabrica_bin();
        cmd.args([command, "--config"])
            .arg(&cfg)
            .env_clear()
            .env("PATH", &path)
            .env("TMPDIR", dir.path())
            .env("GH_TOKEN", "synthetic-agent")
            .env("COPILOT_GITHUB_TOKEN", "synthetic-copilot");
        cmd
    };
    let mut cmd = preflight("doctor");
    cmd.arg("--json");
    for (mode, status, detail) in [
        ("active", "pass", "ruleset write access"),
        ("denied", "pass", "403"),
        ("bypass", "warn", "agent App 101"),
        ("empty", "fail", "classic Branch Protection"),
        ("weak", "fail", "non_fast_forward"),
        ("plan", "fail", "GitHub Pro"),
    ] {
        let out = cmd.env("TEST_RULES", mode).output().unwrap();
        let report: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(
            out.status.code(),
            Some(i32::from(status == "fail")),
            "{report}"
        );
        let audit = report["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == "rulesets_audit")
            .unwrap();
        assert_eq!(audit["status"], status);
        assert!(
            audit["detail"].as_str().unwrap().contains(detail),
            "{audit}"
        );
    }
    let run = preflight("run")
        .arg("--once")
        .env("TEST_RULES", "empty")
        .output()
        .unwrap();
    assert_eq!(run.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&run.stderr).contains("[FAIL] rulesets_audit"));

    std::fs::remove_file(&log).unwrap();
    let out = cmd.arg("--offline").output().unwrap();
    assert!(out.status.success());
    assert!(!log.exists());
    assert!(!String::from_utf8_lossy(&out.stdout).contains("rulesets_audit"));
}

#[cfg(unix)]
#[test]
fn init_ruleset_provisioning_reports_plans_and_preserves_prior_steps_on_failure() {
    let dir = tempdir().unwrap();
    let log = dir.path().join("calls");
    install_fake_cli_tools(dir.path(), true, &log);
    let target = dir.path().join("target");
    for (existing, status, hint) in [
        ("", "", "would_create"),
        ("yes", "", "would_update"),
        ("", "403", "administration: write"),
        ("yes", "422", "--include-conventional-commits"),
    ] {
        let dry = status.is_empty();
        let out = fabrica_bin()
            .args([
                "init",
                "--repo",
                "acme/demo",
                "--provision-ruleset",
                "--json",
                "--dir",
            ])
            .arg(&target)
            .env_clear()
            .env("TMPDIR", dir.path())
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    dir.path().display(),
                    std::env::var("PATH").unwrap()
                ),
            )
            .env("TEST_EXISTING", existing)
            .env("TEST_WRITE_STATUS", status)
            .args(dry.then_some("--dry-run"))
            .output()
            .unwrap();
        let report: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(out.status.success(), dry, "{report}");
        let item = report["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["category"] == "ruleset")
            .unwrap();
        if dry {
            assert_eq!(item["status"], hint);
            assert!(!target.exists());
        } else {
            assert_eq!(item["status"], "failed");
            assert!(item["message"].as_str().unwrap().contains(hint), "{item}");
            assert!(target.join(".fabrica/config.yml").exists());
        }
    }
    let calls = std::fs::read_to_string(log).unwrap();
    assert_eq!(calls.matches("includes_parents=false").count(), 4);
    assert_eq!(calls.matches("/rulesets/42").count(), 1);
}

#[test]
fn init_ruleset_prints_only_the_configured_payload_and_rejects_merge_before_writes() {
    let dir = tempdir().unwrap();
    let config = dir.path().join(".fabrica/config.yml");
    std::fs::create_dir(config.parent().unwrap()).unwrap();
    std::fs::write(
        &config,
        "version: 1\nmerge:\n  strategy: rebase\nreview:\n  required_approvals: 2\n",
    )
    .unwrap();
    let mut cmd = fabrica_bin();
    cmd.args(["init", "--dir"])
        .arg(dir.path())
        .args([
            "--include-conventional-commits",
            "--required-check",
            "ci",
            "--required-check",
            "fabrica/local-check",
            "--ruleset-enforcement",
            "evaluate",
        ])
        .env_clear();
    let out = cmd.arg("--print-ruleset").output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let body: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(body["name"], "fabrica-default-branch");
    assert_eq!(body["enforcement"], "evaluate");
    let rules = body["rules"].as_array().unwrap();
    let params = |kind: &str| &rules.iter().find(|r| r["type"] == kind).unwrap()["parameters"];
    assert_eq!(params("pull_request")["required_approving_review_count"], 2);
    assert_eq!(params("pull_request")["allowed_merge_methods"][0], "rebase");
    assert_eq!(
        params("required_status_checks")["required_status_checks"],
        serde_json::json!([
            {"context":"ci","integration_id":null},{"context":"fabrica/local-check","integration_id":null}
        ])
    );
    assert_eq!(params("commit_message_pattern")["operator"], "regex");
    assert!(!dir.path().join(".github").exists());
    std::fs::write(config, "version: 1\nmerge:\n  strategy: merge\n").unwrap();
    let out = fabrica_bin()
        .env_clear()
        .args(["init", "--dir"])
        .arg(dir.path())
        .args(["--provision-ruleset", "--include-conventional-commits"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("merge.strategy"));
    assert!(!dir.path().join(".github").exists());
}

#[cfg(unix)]
#[test]
fn doctor_and_run_exit_1_on_unsupported_native_and_warn_on_merged() {
    let dir = tempdir().unwrap();
    let bin_dir = dir.path().join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let log_path = dir.path().join("gh-calls.log");
    install_fake_cli_tools(&bin_dir, false, &log_path);

    let orig_path = std::env::var("PATH").unwrap_or_default();
    let test_path = format!("{}:{orig_path}", bin_dir.display());

    let native_cfg = dir.path().join("native-deps.yml");
    std::fs::write(
        &native_cfg,
        "version: 1\nrepo: acme/demo\nbacklog:\n  backend: issue\n  dependency_source: native\n",
    )
    .unwrap();

    // 1. `fabrica doctor` fails fast on unsupported `native`.
    let doctor_native = fabrica_bin()
        .args([
            "doctor",
            "--config",
            &native_cfg.display().to_string(),
            "--json",
        ])
        .env("PATH", &test_path)
        .env("GH_TOKEN", "ghp_synthetic_agent_token_11111")
        .env("COPILOT_GITHUB_TOKEN", "github_pat_synthetic_copilot_22222")
        .env_remove("FABRICA_REPO")
        .env_remove("COPILOT_HOME")
        .env_remove("FABRICA_AGENT_APP_ID")
        .env_remove("FABRICA_AGENT_APP_KEY_FILE")
        .env_remove("FABRICA_GITHUB_READ_APP_ID")
        .env_remove("FABRICA_GITHUB_READ_APP_KEY_FILE")
        .env_remove("FABRICA_GITHUB_READ_TOKEN")
        .output()
        .expect("run fabrica doctor");

    assert_eq!(
        doctor_native.status.code(),
        Some(1),
        "expected doctor failure, stdout={}, stderr={}",
        String::from_utf8_lossy(&doctor_native.stdout),
        String::from_utf8_lossy(&doctor_native.stderr)
    );
    let parsed: Value = serde_json::from_slice(&doctor_native.stdout).expect("valid doctor JSON");
    assert_eq!(parsed["ok"], false);
    assert!(parsed["checks"].as_array().unwrap().iter().any(|c| {
        c["name"] == "backlog_dependency_source"
            && c["status"] == "fail"
            && c["detail"]
                .as_str()
                .is_some_and(|d| d.contains("native") && d.contains("blockedBy"))
    }));

    // 2. `fabrica run --once` fails the same startup check before acquiring the instance lock.
    let run_native = fabrica_bin()
        .args([
            "run",
            "--config",
            &native_cfg.display().to_string(),
            "--once",
        ])
        .env("PATH", &test_path)
        .env("GH_TOKEN", "ghp_synthetic_agent_token_11111")
        .env("COPILOT_GITHUB_TOKEN", "github_pat_synthetic_copilot_22222")
        .env_remove("FABRICA_REPO")
        .env_remove("COPILOT_HOME")
        .env_remove("FABRICA_AGENT_APP_ID")
        .env_remove("FABRICA_AGENT_APP_KEY_FILE")
        .env_remove("FABRICA_GITHUB_READ_APP_ID")
        .env_remove("FABRICA_GITHUB_READ_APP_KEY_FILE")
        .env_remove("FABRICA_GITHUB_READ_TOKEN")
        .output()
        .expect("run fabrica run");
    assert_eq!(
        run_native.status.code(),
        Some(1),
        "expected startup preflight failure, stderr={}",
        String::from_utf8_lossy(&run_native.stderr)
    );
    let run_stderr = String::from_utf8_lossy(&run_native.stderr);
    assert!(
        run_stderr.contains("backlog_dependency_source") && run_stderr.contains("native"),
        "expected startup preflight to report backlog_dependency_source failure, stderr={run_stderr}"
    );

    // 3. `fabrica doctor` under `merged` warns, passes (`ok: true`, exit 0), and emits
    //    `backlog.capability_unavailable` (`capability: "blocked_by"`, `fallback: "table"`) once.
    let merged_cfg = dir.path().join("merged-deps.yml");
    std::fs::write(
        &merged_cfg,
        "version: 1\nrepo: acme/demo\nbacklog:\n  backend: issue\n  dependency_source: merged\n",
    )
    .unwrap();
    let doctor_merged = fabrica_bin()
        .args([
            "doctor",
            "--config",
            &merged_cfg.display().to_string(),
            "--json",
        ])
        .env("PATH", &test_path)
        .env("GH_TOKEN", "ghp_synthetic_agent_token_11111")
        .env("COPILOT_GITHUB_TOKEN", "github_pat_synthetic_copilot_22222")
        .env_remove("FABRICA_REPO")
        .env_remove("COPILOT_HOME")
        .env_remove("FABRICA_AGENT_APP_ID")
        .env_remove("FABRICA_AGENT_APP_KEY_FILE")
        .env_remove("FABRICA_GITHUB_READ_APP_ID")
        .env_remove("FABRICA_GITHUB_READ_APP_KEY_FILE")
        .env_remove("FABRICA_GITHUB_READ_TOKEN")
        .output()
        .expect("run fabrica doctor merged");
    assert!(
        doctor_merged.status.success(),
        "merged fallback doctor should exit 0, stdout={}, stderr={}",
        String::from_utf8_lossy(&doctor_merged.stdout),
        String::from_utf8_lossy(&doctor_merged.stderr)
    );
    let merged_json: Value =
        serde_json::from_slice(&doctor_merged.stdout).expect("valid merged doctor JSON");
    assert_eq!(merged_json["ok"], true);
    assert!(merged_json["checks"].as_array().unwrap().iter().any(|c| {
        c["name"] == "checks_write"
            && c["status"] == "warn"
            && c["detail"].as_str().unwrap().contains("GH_TOKEN")
    }));
    assert!(merged_json["checks"].as_array().unwrap().iter().any(|c| {
        c["name"] == "backlog_dependency_source"
            && c["status"] == "warn"
            && c["detail"].as_str().is_some_and(|d| d.contains("table"))
    }));
    let merged_stderr = String::from_utf8_lossy(&doctor_merged.stderr);
    let cap_lines: Vec<Value> = merged_stderr
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|v| v["event"] == "backlog.capability_unavailable")
        .collect();
    assert_eq!(
        cap_lines.len(),
        1,
        "expected exactly one backlog.capability_unavailable event, stderr={merged_stderr}"
    );
    assert_eq!(cap_lines[0]["capability"], "blocked_by");
    assert_eq!(cap_lines[0]["fallback"], "table");
}

#[cfg(unix)]
#[test]
fn doctor_and_run_reject_token_check_run_enforcement_before_startup() {
    let dir = tempdir().unwrap();
    let bin = dir.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    install_fake_cli_tools(&bin, false, &dir.path().join("gh-calls.log"));
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let config = dir.path().join("checks.yml");
    std::fs::write(
        &config,
        "version: 1\nrepo: acme/demo\nchecks:\n  github_check_runs: {mode: enforce}\n",
    )
    .unwrap();
    for (cmd, flag) in [("doctor", "--json"), ("run", "--once")] {
        let output = fabrica_bin()
            .args([cmd, flag, "--config"])
            .arg(&config)
            .env("PATH", &path)
            .env("GH_TOKEN", "ghp_synthetic_agent_token_11111")
            .env("COPILOT_GITHUB_TOKEN", "github_pat_synthetic_copilot_22222")
            .env_remove("FABRICA_AGENT_APP_ID")
            .env_remove("FABRICA_AGENT_APP_KEY_FILE")
            .env_remove("FABRICA_REPO")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        if cmd == "doctor" {
            let report: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert!(
                report["checks"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|c| { c["name"] == "checks_write" && c["status"] == "fail" })
            );
        } else {
            assert!(String::from_utf8_lossy(&output.stderr).contains("checks: write"));
        }
    }
}

#[cfg(unix)]
#[test]
fn backlog_sync_dependencies_scopes_implicit_config_to_target_repo() {
    let dir = tempdir().unwrap();
    let git = |args: &[&str]| {
        assert!(
            Command::new("git")
                .args(args)
                .current_dir(dir.path())
                .status()
                .unwrap()
                .success()
        );
    };
    git(&["init", "-q"]);
    std::fs::create_dir(dir.path().join(".fabrica")).unwrap();
    std::fs::write(
        dir.path().join(".fabrica/config.yml"),
        "version: 1\nrepo: acme/demo\nbacklog:\n  issue: 8\n  label: local-backlog\n",
    )
    .unwrap();
    let bin_dir = dir.path().join("bin");
    std::fs::create_dir(&bin_dir).unwrap();
    let log = dir.path().join("gh-calls.log");
    install_fake_cli_tools(&bin_dir, true, &log);
    let path = format!("{}:{}", bin_dir.display(), std::env::var("PATH").unwrap());

    let check = |args: &[&str], env_repo: Option<&str>, expected: u64| {
        std::fs::write(&log, "").unwrap();
        let mut cmd = fabrica_bin();
        cmd.current_dir(dir.path())
            .args(["backlog", "sync-dependencies", "--json"])
            .args(args)
            .env("PATH", &path)
            .env_remove("GH_TOKEN")
            .env_remove("FABRICA_REPO")
            .env_remove("FABRICA_AGENT_APP_ID")
            .env_remove("FABRICA_AGENT_APP_KEY_FILE");
        if let Some(repo) = env_repo {
            cmd.env("FABRICA_REPO", repo);
        }
        let output = cmd.output().unwrap();
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert!(output.status.success(), "{report}");
        assert_eq!(report["repo"], "acme/demo");
        assert_eq!(
            report["backlog_issue"], expected,
            "args={args:?}, env_repo={env_repo:?}"
        );
        let calls = std::fs::read_to_string(&log).unwrap();
        assert_eq!(calls.contains("labels=fabrica%3Abacklog"), expected == 7);
        assert!(!calls.contains("local-backlog"));
    };

    let target = &["--repo", "acme/demo"];
    check(&[], None, 8);
    check(target, None, 7);

    git(&[
        "config",
        "remote.origin.url",
        "https://github.com/other/repo.git",
    ]);
    check(target, None, 7);
    check(&[], Some("acme/demo"), 7);
    check(
        &["--repo", "acme/demo", "--config", ".fabrica/config.yml"],
        None,
        8,
    );

    git(&[
        "config",
        "remote.origin.url",
        "https://github.com/ACME/DEMO.git",
    ]);
    check(target, Some("other/repo"), 8);
    check(&[], Some(" acme/demo "), 8);
}

#[cfg(unix)]
#[test]
fn backlog_sync_dependencies_defaults_to_dry_run_and_applies_without_mutating_backlog() {
    let dir = tempdir().unwrap();
    let bin_dir = dir.path().join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let log_path = dir.path().join("gh-calls.log");
    install_fake_cli_tools(&bin_dir, true, &log_path);

    let orig_path = std::env::var("PATH").unwrap_or_default();
    let test_path = format!("{}:{orig_path}", bin_dir.display());
    let cfg_path = dir.path().join("config.yml");
    std::fs::write(&cfg_path, "version: 1\nrepo: acme/demo\n").unwrap();

    // 1. Default dry-run reports `would_create` and makes zero write calls.
    let dry_out = fabrica_bin()
        .args([
            "backlog",
            "sync-dependencies",
            "--config",
            &cfg_path.display().to_string(),
            "--json",
        ])
        .env("PATH", &test_path)
        .env("GH_TOKEN", "ghp_synthetic_agent_token_11111")
        .env_remove("FABRICA_REPO")
        .env_remove("FABRICA_AGENT_APP_ID")
        .env_remove("FABRICA_AGENT_APP_KEY_FILE")
        .output()
        .expect("run fabrica backlog sync-dependencies");
    assert!(
        dry_out.status.success(),
        "dry-run failed: stdout={}, stderr={}",
        String::from_utf8_lossy(&dry_out.stdout),
        String::from_utf8_lossy(&dry_out.stderr)
    );
    let dry_json: Value = serde_json::from_slice(&dry_out.stdout).expect("valid dry-run JSON");
    assert_eq!(dry_json["ok"], true);
    assert_eq!(dry_json["dry_run"], true);
    assert_eq!(dry_json["backlog_issue"], 7);
    assert_eq!(dry_json["summary"]["would_create"], 1);
    assert_eq!(dry_json["summary"]["created"], 0);
    let dry_log = std::fs::read_to_string(&log_path).unwrap();
    assert!(!dry_log.contains("/dependencies/blocked_by"));
    assert!(!dry_log.contains("PATCH"));

    // 2. `--apply` creates the missing edge without mutating Backlog Issue Markdown.
    std::fs::write(&log_path, "").unwrap();
    let apply_out = fabrica_bin()
        .args([
            "backlog",
            "sync-dependencies",
            "--config",
            &cfg_path.display().to_string(),
            "--apply",
            "--json",
        ])
        .env("PATH", &test_path)
        .env("GH_TOKEN", "ghp_synthetic_agent_token_11111")
        .env_remove("FABRICA_REPO")
        .env_remove("FABRICA_AGENT_APP_ID")
        .env_remove("FABRICA_AGENT_APP_KEY_FILE")
        .output()
        .expect("run fabrica backlog sync-dependencies --apply");
    assert!(
        apply_out.status.success(),
        "apply failed: stdout={}, stderr={}",
        String::from_utf8_lossy(&apply_out.stdout),
        String::from_utf8_lossy(&apply_out.stderr)
    );
    let apply_json: Value = serde_json::from_slice(&apply_out.stdout).expect("valid apply JSON");
    assert_eq!(apply_json["ok"], true);
    assert_eq!(apply_json["dry_run"], false);
    assert_eq!(apply_json["summary"]["created"], 1);
    let apply_log = std::fs::read_to_string(&log_path).unwrap();
    assert!(apply_log.contains("/repos/acme/demo/issues/11/dependencies/blocked_by"));
    assert!(apply_log.contains("90010"));
    assert!(!apply_log.contains("PATCH"));

    // 3. Unsupported hosts report a capability failure, not a duplicate instance.
    let unsupported_bin = dir.path().join("bin-unsupported");
    std::fs::create_dir_all(&unsupported_bin).unwrap();
    install_fake_cli_tools(&unsupported_bin, false, &log_path);
    let unsupported_path = format!("{}:{orig_path}", unsupported_bin.display());
    let unsupported_out = fabrica_bin()
        .args([
            "backlog",
            "sync-dependencies",
            "--config",
            &cfg_path.display().to_string(),
            "--json",
        ])
        .env("PATH", &unsupported_path)
        .env("GH_TOKEN", "ghp_synthetic_agent_token_11111")
        .env_remove("FABRICA_REPO")
        .env_remove("FABRICA_AGENT_APP_ID")
        .env_remove("FABRICA_AGENT_APP_KEY_FILE")
        .output()
        .expect("run fabrica backlog sync-dependencies on unsupported host");
    assert_eq!(unsupported_out.status.code(), Some(1));
    let report: Value = serde_json::from_slice(&unsupported_out.stdout).unwrap();
    assert_eq!(report["ok"], false);
    assert!(
        report["error"]
            .as_str()
            .is_some_and(|error| error.contains("blocked_by is unavailable"))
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
