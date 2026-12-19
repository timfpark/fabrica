use serde_json::Value;
use std::process::Command;
use tempfile::tempdir;

#[cfg(unix)]
#[path = "support/exec.rs"]
mod exec;
#[cfg(unix)]
use exec::write_exec_script;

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
fn doctor_rejects_unavailable_merge_policies_in_explicit_config() {
    let dir = tempdir().unwrap();
    let config = dir.path().join("merge.yml");
    for (field, value) in [
        ("mode", "auto_merge"),
        ("mode", "merge_queue"),
        ("update_branch", "server_first"),
    ] {
        std::fs::write(&config, format!("version: 1\nmerge: {{{field}: {value}}}")).unwrap();
        let output = fabrica_bin()
            .args(["doctor", "--offline", "--json", "--config"])
            .arg(&config)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert!(report["checks"].as_array().unwrap().iter().any(|check| {
            check["status"] == "fail"
                && check["detail"].as_str().is_some_and(|detail| {
                    detail.contains(&format!("merge.{field}")) && detail.contains(value)
                })
        }));
    }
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
    write_exec_script(
        bin_dir,
        "copilot",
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
    );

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
HOME="{fixture_dir}"
ARGS="$*"
hdr() {{
  printf 'HTTP/2.0 %s\r\nDate: Tue, 15 Dec 2026 11:00:00 GMT\r\n\r\n' "$1"
}}
if [[ "$ARGS" == "repo view --json nameWithOwner --jq .nameWithOwner" ]]; then
  echo acme/demo
elif [[ "$ARGS" == *"/user"* ]]; then
  if [[ -n "${{TEST_NO_AUTH:-}}" ]]; then echo 'private-auth-error' >&2; exit 1; fi
  hdr "200 OK"
  cat <<'JSON'
{{"login":"agent-alpha","type":"User"}}
JSON
elif [[ "$ARGS" == *"GET /versions"* ]]; then
  hdr "200 OK"; echo '["2022-11-28"]'
elif [[ "$ARGS" == *"GET /orgs/acme/issue-types"* ]]; then
  hdr "200 OK"; echo '[{{"name":"Defect"}}]'
elif [[ "$ARGS" == *"/graphql"* ]]; then
  hdr "200 OK"
  if [[ "$BODY_DATA" == *"DeliveryCapabilities"* ]]; then
    queue=null; permission=WRITE; squash=true
    case "${{TEST_DELIVERY:-}}" in
      queue) queue='{{"configuration":{{"mergeMethod":"SQUASH","mergingStrategy":"ALLGREEN"}}}}' ;;
      permission) permission=READ ;;
      method) squash=false ;;
      unknown) echo '{{"errors":[{{"message":"unavailable"}}]}}'; exit 0 ;;
    esac
    echo '{{"data":{{"repository":{{"nameWithOwner":"acme/demo","defaultBranchRef":{{"name":"trunk","branchProtectionRule":null}},"isArchived":false,"isDisabled":false,"viewerPermission":"'"$permission"'","squashMergeAllowed":'"$squash"',"mergeCommitAllowed":true,"rebaseMergeAllowed":true,"autoMergeAllowed":false,"mergeQueue":'"$queue"'}}}}}}'
  elif [[ "$BODY_DATA" == *"isPinned"* ]]; then
    pinned=true
    if [[ -f "$HOME/backlog" && ! -f "$HOME/pinned" ]]; then pinned=false; fi
    printf '{{"data":{{"repository":{{"issue":{{"isPinned":%s}}}}}}}}' "$pinned"
  elif [[ "$BODY_DATA" == *"issueOrPullRequest"* ]]; then
    if [[ -f "$HOME/linked" ]]; then cat "$HOME/linked"; exit 0; fi
    if [[ -f "$HOME/states" ]]; then
      cat "$HOME/states"
      if [[ -f "$HOME/next-states" ]]; then mv "$HOME/next-states" "$HOME/states"; fi
      exit 0
    fi
    cat <<'JSON'
{batch_states_resp}
JSON
  elif [[ "$BODY_DATA" == *"blockedBy"* && -n "${{DENY_PROBE:-}}" ]]; then
    echo '{{"errors":[{{"type":"FORBIDDEN","message":"fixture-private-error"}}]}}'
  else
    cat <<'JSON'
{graphql_probe_resp}
JSON
  fi
elif [[ "$ARGS" == *"/dependencies/blocked_by"* ]]; then
  if [[ "$ARGS" == *"/issues/12/"* ]]; then
    hdr "403 Forbidden"; echo '{{"message":"fixture-private-error"}}'; exit 1
  fi
  if [[ -f "$HOME/after-link" ]]; then cp "$HOME/after-link" "$HOME/linked"; fi
  hdr "201 Created"
  printf '{{}}'
elif [[ "$ARGS" == *"/git/ref/heads/trunk"* ]]; then
  if [[ -n "${{MOVE_HEAD:-}}" && -f "$HOME/seen" ]]; then
    hdr "200 OK"; echo '{{"object":{{"sha":"eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee"}}}}'; exit 0
  fi
  if [[ -n "${{MOVE_HEAD:-}}" ]]; then touch "$HOME/seen"; fi
  hdr "200 OK"; echo '{{"object":{{"sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}}}}'
elif [[ "$ARGS" == *"/git/ref/heads/fabrica/onboard"* ]]; then
  if [[ ! -f "$HOME/branch" ]]; then hdr "404 Not Found"; echo '{{}}'; exit 1; fi
  hdr "200 OK"; echo '{{"object":{{"sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}}}}'
elif [[ "$ARGS" == *"GET /repos/acme/demo/commits/trunk"* ]]; then
  hdr "200 OK"; echo '{{"commit":{{"tree":{{"sha":"tree"}}}}}}'
elif [[ "$ARGS" == *"GET /repos/acme/demo/git/ref/fabrica/locks/runner/"* ]]; then
  hdr "200 OK"
  if [[ ! -f "$HOME/held" ]]; then
    echo '{{"object":{{"sha":"candidate"}}}}'
  elif [[ ! -f "$HOME/observed" ]]; then
    touch "$HOME/observed"; echo '{{"object":{{"sha":"initial"}}}}'
  else
    echo '{{"object":{{"sha":"renewed"}}}}'
  fi
elif [[ "$ARGS" == *"GET /repos/acme/demo/git/commits/"* && -f "$HOME/held" ]]; then
  hdr "200 OK"; cat "$HOME/${{5##*/}}"
elif [[ "$ARGS" == *"POST /repos/acme/demo/git/commits"* && "$BODY_DATA" == *"fabrica:lease "* ]]; then
  hdr "201 Created"; echo '{{"sha":"candidate","message":"","committer":{{"date":"2026-12-15T11:00:00Z"}}}}'
elif [[ "$ARGS" == *"POST /repos/acme/demo/git/refs"* && -f "$HOME/held" ]]; then
  hdr "422 Conflict"; echo '{{}}'; exit 1
elif [[ "$ARGS" == *"DELETE /repos/acme/demo/git/refs/fabrica/locks/runner/"* ]]; then
  hdr "204 No Content"
elif [[ "$ARGS" == *"PATCH /repos/acme/demo/git/refs/fabrica/locks/runner/"* ]]; then
  if [[ "${{LEASE_POLL_WAIT_FOR:-}}" != "rejected" ]]; then hdr "200 OK"; echo '{{}}'; exit 0; fi
  touch "$HOME/rejected"
  hdr "422 Conflict"; echo '{{}}'; exit 1
elif [[ "$ARGS" == *"/issues?state=open&assignee="* ]]; then
  if [[ -n "${{LEASE_POLL_WAIT_FOR:-}}" ]]; then
    for _ in {{1..100}}; do
      if [[ -f "$HOME/$LEASE_POLL_WAIT_FOR" ]]; then break; fi
      sleep 0.05
    done
    if [[ ! -f "$HOME/$LEASE_POLL_WAIT_FOR" ]]; then
      echo "Timed out waiting for $LEASE_POLL_WAIT_FOR" >&2; exit 1
    fi
  fi
  hdr "200 OK"; echo '[]'
elif [[ "$ARGS" == *"GET /repos/acme/demo/git/commits/"* ]]; then
  hdr "200 OK"
  if [[ "$ARGS" == *"/bbbbbbbb"* ]]; then
    cat "$HOME/commit"
  else
    echo '{{"tree":{{"sha":"cccccccccccccccccccccccccccccccccccccccc"}}}}'
  fi
elif [[ "$ARGS" == *"GET /repos/acme/demo/git/trees/"* ]]; then
  hdr "200 OK"
  if [[ "$ARGS" == *"/dddddddd"* ]]; then cat "$HOME/pending"
  elif [[ -f "$HOME/tree" ]]; then cat "$HOME/tree"
  else echo '{{"tree":[],"truncated":false}}'; fi
elif [[ "$ARGS" == *"GET /repos/acme/demo/git/blobs/"* ]]; then
  hdr "200 OK"; cat "$HOME/${{5##*/}}"
elif [[ "$ARGS" == *"POST /repos/acme/demo/git/trees"* ]]; then
  echo "$BODY_DATA" > "$HOME/changes"
  hdr "201 Created"; echo '{{"sha":"dddddddddddddddddddddddddddddddddddddddd"}}'
elif [[ "$ARGS" == *"POST /repos/acme/demo/git/commits"* ]]; then
  echo "$BODY_DATA" > "$HOME/new-commit"
  hdr "201 Created"; echo '{{"sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}}'
elif [[ "$ARGS" == *"POST /repos/acme/demo/git/refs"* ]]; then
  touch "$HOME/branch"; hdr "201 Created"; echo '{{}}'
elif [[ "$ARGS" == *"GET /repos/acme/demo/pulls?"* ]]; then
  hdr "200 OK"
  if [[ -f "$HOME/pr" ]]; then cat "$HOME/pr"; else echo '[]'; fi
elif [[ "$ARGS" == *"POST /repos/acme/demo/pulls"* ]]; then
  if [[ -n "${{DENY_PR:-}}" ]]; then hdr "403 Forbidden"; echo '{{}}'; exit 1; fi
  hdr "201 Created"
  pr='{{"number":24,"title":"chore: set up Fabrica","state":"open","head":{{"repo":{{"full_name":"acme/demo"}},"ref":"fabrica/onboard","sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}},"base":{{"ref":"trunk","sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}}}}'
  echo "[$pr]" > "$HOME/pr"; echo "$pr"
elif [[ "$ARGS" == *"POST /repos/acme/demo/issues "* ]]; then
  touch "$HOME/backlog"
  if [[ -n "${{LOST_ISSUE_RESPONSE:-}}" ]]; then hdr "502 Bad Gateway"; echo '{{}}'; exit 1; fi
  hdr "201 Created"; echo '{{"number":7,"html_url":"https://github.com/acme/demo/issues/7"}}'
elif [[ "$ARGS" == "issue pin 7 --repo acme/demo" ]]; then
  touch "$HOME/pinned"
elif [[ "$ARGS" == *"/repos/acme/demo/issues/9"* ]]; then
  hdr "200 OK"; echo '{{"number":9,"title":"Closed","state":"closed"}}'
elif [[ "$ARGS" == *"/repos/acme/demo/issues/404"* || "$ARGS" == *"labels=unreadable&"* ]]; then
  hdr "404 Not Found"; echo '{{}}'; exit 1
elif [[ "$ARGS" == *"labels=ambiguous&"* ]]; then
  hdr "200 OK"; echo '[{{"number":7,"title":"First","state":"open"}},{{"number":8,"title":"Second","state":"open"}}]'
elif [[ "$ARGS" == *"/repos/acme/demo/issues/10"* ]]; then
  hdr "200 OK"
  cat <<'JSON'
{{"id":90010,"number":10,"title":"Base","state":"open","labels":[],"assignees":[]}}
JSON
elif [[ "$ARGS" == *"/repos/acme/demo/issues/7"* ]]; then
  if [[ -n "${{DENY_BACKLOG_READ:-}}" ]]; then
    hdr "403 Forbidden"; echo '{{"message":"fixture-private-error"}}'; exit 1
  fi
  hdr "200 OK"
  if [[ -f "$HOME/backlog-issue" ]]; then
    cat "$HOME/backlog-issue"
    if [[ -f "$HOME/next-backlog" ]]; then mv "$HOME/next-backlog" "$HOME/backlog-issue"; fi
    exit 0
  fi
  if [[ -n "${{TEST_FRESH:-}}" ]]; then echo '{starter_issue}'; exit 0; fi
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
  if [[ -n "${{TEST_FRESH:-}}" && ! -f "$HOME/backlog" ]]; then echo '[]'; exit 0; fi
  cat <<'JSON'
[{{"number":7,"title":"Backlog","state":"open","labels":[],"assignees":[]}}]
JSON
elif [[ "$ARGS" == *"/codeowners/errors?ref="* ]]; then
  hdr "200 OK"
  if [[ -f "$HOME/owner-errors" ]]; then cat "$HOME/owner-errors"; else echo '{{"errors":[]}}'; fi
elif [[ "$ARGS" == *"/rules/branches/trunk?"* ]]; then
  if [[ "${{GH_TOKEN:-}}" == "fixture-denied" ]]; then hdr "403 Forbidden"; echo '{{}}'; exit 1; fi
  if [[ -f "$HOME/next-rules" ]]; then mv "$HOME/next-rules" "$HOME/active"; hdr "200 OK"; echo '[]'; exit 0; fi
  if [[ -f "$HOME/active" ]]; then hdr "200 OK"; cat "$HOME/active"; exit 0; fi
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
  if [[ -f "$HOME/policies" ]]; then
    cat "$HOME/policies"
    if [[ -f "$HOME/next-policies" ]]; then mv "$HOME/next-policies" "$HOME/policies"; fi
    exit 0
  fi
  echo '[{{"id":1,"name":"org","source_type":"Organization","target":"branch","enforcement":"active"}},{{"id":2,"name":"local","source_type":"Repository","target":"branch","enforcement":"active"}}]'
elif [[ "$ARGS" == *"GET /repos/acme/demo/rulesets/42?"* && -f "$HOME/detail" ]]; then
  hdr "200 OK"; cat "$HOME/detail"
elif [[ "$ARGS" == *"/rulesets/1?"* ]]; then
  if [[ -f "$HOME/parent" ]]; then hdr "200 OK"; cat "$HOME/parent"; exit 0; fi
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
  if [[ -f "$HOME/after" ]]; then cp "$HOME/after" "$HOME/active"; fi
elif [[ "$ARGS" == *"POST /repos/acme/demo/labels"* ]]; then
  echo "$BODY_DATA" >> "$HOME/labels"; hdr "201 Created"; echo '{{}}'
elif [[ "$ARGS" == *"/labels"* ]]; then
  hdr "200 OK"
  if [[ -f "$HOME/labels" ]]; then printf '[%s]' "$(paste -sd, "$HOME/labels")"; else echo '[]'; fi
elif [[ "$ARGS" == *"/repos/acme/demo"* ]]; then
  hdr "200 OK"
  if [[ -n "${{TEST_PERSONAL_REPO:-}}" ]]; then
    echo '{{"full_name":"acme/demo","default_branch":"trunk","has_issues":true,"owner":{{"type":"User"}}}}'; exit 0
  fi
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
        fixture_dir = bin_dir.display(),
        batch_states_resp = batch_states_resp,
        graphql_probe_resp = graphql_probe_resp,
        backlog_body = backlog_body,
        starter_issue = serde_json::json!({"number":7,"title":"Backlog","state":"open","body":fabrica_core::init::STARTER_BACKLOG_ISSUE_BODY}),
    );

    write_exec_script(bin_dir, "gh", &gh_script);
}

#[cfg(unix)]
mod onboard {
    use super::*;
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use fabrica_core::governance::{RulesetOptions, build_default_branch_ruleset};
    use fabrica_core::init::{
        ADR_0002_LABELS, STARTER_BACKLOG_ISSUE_BODY, starter_repository_files,
    };
    use serde_json::json;
    use std::fs;
    use std::io::{Read, Seek, Write};
    use std::net::TcpListener;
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
        // Preserve the order of stderr diagnostics and stdout launch instructions.
        let mut output = tempfile::tempfile().unwrap();
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(output.try_clone().unwrap())
            .stderr(output.try_clone().unwrap())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        let status = child.wait().unwrap();
        output.rewind().unwrap();
        let mut text = String::new();
        output.read_to_string(&mut text).unwrap();
        assert_eq!(status.success(), success, "{text}");
        assert!(!text.contains("synthetic-operator-secret"));
        text
    }

    fn snapshot(dir: &Path, name: &str, files: &[Value]) {
        let mut tree = vec![];
        for (i, file) in files.iter().enumerate() {
            let sha = format!("{:040x}", i + 1);
            let blob = json!({"encoding":"base64","content":STANDARD.encode(file["content"].as_str().unwrap())});
            fs::write(dir.join(&sha), blob.to_string()).unwrap();
            tree.push(json!({"path":file["path"],"mode":"100644","type":"blob","sha":sha}));
        }
        fs::write(
            dir.join(name),
            json!({"tree":tree,"truncated":false}).to_string(),
        )
        .unwrap();
    }

    const CHOICES: &str =
        "yes\ncargo test\nbuild, unit tests\n2\nrebase\n.fabrica/**,tools/check\n@acme/team\n";

    fn merged(dir: &Path) -> (Command, Value) {
        fs::write(dir.join("backlog-issue"), backlog_issue("")).unwrap();
        merged_with(dir, "")
    }

    fn backlog_issue(rows: &str) -> String {
        json!({"number":7,"title":"Backlog","state":"open","body":format!("{STARTER_BACKLOG_ISSUE_BODY}{rows}")}).to_string()
    }

    fn merged_with(dir: &Path, extra: &str) -> (Command, Value) {
        merged_config(dir, "", extra)
    }

    fn merged_config(dir: &Path, checks: &str, extra: &str) -> (Command, Value) {
        let mut cmd = checkout(dir);
        cmd.arg("--stdin").env("TEST_RULES", "empty");
        let yaml = &format!(
            "version: 1\nchecks:\n  local_command: cargo test\n{checks}review:\n  required_approvals: 2\nmerge:\n  strategy: rebase\n  require_human_paths: [.github/CODEOWNERS]\n# Fabrica required CI contexts: [\"build\",\"unit tests\"]\n{extra}"
        );
        let mut files: Vec<_> = starter_repository_files(None)
            .into_iter()
            .map(|f| json!({"path":f.relative_path, "content":f.content}))
            .collect();
        files[0]["content"] = json!(yaml);
        files.push(json!({"path":"AGENTS.md","content":"Fabrica"}));
        files.push(
            json!({"path":".github/CODEOWNERS","content":"/.github/CODEOWNERS @acme/team\n"}),
        );
        snapshot(dir, "tree", &files);
        let labels = ADR_0002_LABELS
            .iter()
            .map(|l| json!({"name":l.name}).to_string())
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(dir.join("labels"), labels).unwrap();
        fs::write(dir.join("policies"), "[]").unwrap();
        let cfg = fabrica_core::init::onboard::parse_config(yaml, "acme/demo").unwrap();
        let plan = build_default_branch_ruleset(
            &cfg,
            &RulesetOptions {
                required_checks: vec!["build".into(), "unit tests".into()],
                ..RulesetOptions::default()
            },
        )
        .unwrap();
        (cmd, plan.as_json().clone())
    }

    const APPS: [&str; 5] = ["alejandro", "beatriz", "carlos", "fernanda", "readonly"];

    fn provisioned(dir: &Path, cmd: &mut Command) {
        let pool = dir.join("fabrica/pools/shared");
        fs::create_dir_all(&pool).unwrap();
        let pem = pool.join("fixture.pem");
        assert!(
            Command::new("openssl")
                .args(["genrsa", "-out"])
                .arg(&pem)
                .arg("2048")
                .output()
                .unwrap()
                .status
                .success()
        );
        let mut data = json!({"version":1, "repo":"acme/other", "agents":{},
            "telemetry":{"ingest_token":"fixture-telemetry"}});
        for (i, name) in APPS.iter().enumerate() {
            let key = pool.join(format!("agent's ${name}.pem"));
            fs::copy(&pem, &key).unwrap();
            let record = json!({"slug_key":name,"display_name":name,"app_id":i+1,
                "app_slug":format!("team-{name}"),"app_name":name,
                "bot_login":format!("team-{name}[bot]"),"key_file":key});
            if *name == "readonly" {
                data["read_only_app"] = record;
            } else {
                data["agents"][name] = record;
            }
        }
        fs::write(pool.join("pool.json"), data.to_string()).unwrap();
        let home = dir.join("operator's $copilot");
        fs::create_dir(&home).unwrap();
        fs::write(
            home.join("settings.json"),
            r#"{"sandbox":{"auth":{"gh":false,"git":false}}}"#,
        )
        .unwrap();
        cmd.env("COPILOT_HOME", home)
            .env("FABRICA_TRUSTED_AGENT_LOGINS", "unselected[bot]")
            .env("FABRICA_GITHUB_READ_APP_ID", "wrong");
    }

    fn handoff(dir: &Path, cmd: &mut Command, ids: [usize; 3], failure: Option<&str>) -> String {
        use fabrica_core::pool::{build_agent_app_manifest, build_read_only_app_manifest};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        cmd.env("FABRICA_GITHUB_API_BASE_URL", format!("http://{addr}"));
        let mut requests = Vec::new();
        let mut read = build_read_only_app_manifest("ro", "acme/demo", "").default_permissions;
        let mut write = build_agent_app_manifest("agent", "acme/demo", "").default_permissions;
        let requested = write.clone();
        if dir.join("legacy-grants").exists() {
            write.remove("checks");
            write.remove("statuses");
            read.remove("statuses");
        }
        let app = |id: usize| {
            let permissions = if id == 5 {
                &read
            } else if failure == Some("approval") {
                &requested
            } else {
                &write
            };
            json!({"id":id,"slug":format!("team-{}", APPS[id-1]),"permissions":permissions,
                "owner":{"type":"Organization","login":"app-owners"}})
        };
        let install = "GET /repos/acme/demo/installation ";
        for id in ids.into_iter().chain([5]) {
            requests.push(("GET /app ", app(id)));
            let installation = if failure == Some("probe") && id == ids[0] {
                json!({"id":id,"message":"fixture-incomplete"})
            } else {
                json!({"id":id,"permissions":if id==5 { &read } else { &write }})
            };
            requests.push((install, installation));
        }
        if !matches!(
            failure,
            Some("protection" | "backlog" | "required" | "approval" | "probe")
        ) {
            for id in ids {
                let token = if failure == Some(APPS[id - 1]) {
                    "fixture-denied"
                } else {
                    "fixture-agent"
                };
                requests.push(("GET /app ", app(id)));
                let mut live = write.clone();
                if failure == Some("revoked") && id == ids[1] {
                    live.remove("checks");
                }
                let grants = json!({"id":id,"permissions":live});
                requests.push((install, grants.clone()));
                requests.push((install, grants));
                requests.push((
                    "POST /app/installations/",
                    json!({"token":token,"permissions":live}),
                ));
                requests.push((install, json!({"id":5,"permissions":read})));
                if !read.contains_key("statuses") && !dir.join("statuses-disabled").exists() {
                    requests.push(("GET /app ", app(5)));
                }
                if token != "fixture-denied" {
                    requests.push((install, json!({"id":id,"permissions":write})));
                }
            }
        }
        let active = dir.join("active");
        let drift = failure == Some("protection");
        let server = std::thread::spawn(move || {
            for (prefix, body) in requests {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0; 8192];
                let n = stream.read(&mut buf).unwrap();
                assert!(buf[..n].starts_with(prefix.as_bytes()), "expected {prefix}");
                if prefix.starts_with("POST") {
                    assert!(
                        String::from_utf8_lossy(&buf[..n])
                            .lines()
                            .next()
                            .unwrap()
                            .ends_with("/access_tokens HTTP/1.1")
                    );
                }
                if drift && active.exists() {
                    fs::remove_file(&active).unwrap();
                }
                let body = body.to_string();
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
            }
        });
        let names = ids.map(|id| APPS[id - 1]).join(",");
        let text = run(cmd, &format!("y\nshared\n{names}\n"), failure.is_none());
        assert!(!text.contains("PRIVATE KEY") && !text.contains("fixture-"));
        if failure.is_none() {
            assert!(
                text.contains("https://github.com/acme/demo/issues/7")
                    && text.contains("needs-triage"),
                "{text}"
            );
        } else {
            assert!(
                !text.contains("Launch ready")
                    && !text.contains("```sh")
                    && !text.contains("fabrica run")
            );
            assert!(text.contains("rerun `fabrica onboard`"));
        }
        // Wake an outstanding accept if a regression skips a doctor's requests.
        let _ = std::net::TcpStream::connect(addr);
        server.join().unwrap();
        text
    }

    fn execute_blocks(dir: &Path, text: &str, ids: [usize; 3], headless: bool) {
        let bin = dir.join("stubs");
        fs::create_dir_all(&bin).unwrap();
        for (tool, script) in [
            (
                "git",
                r#"test "$1" = clone
test "$3" = https://github.com/acme/demo.git
touch "$4/cloned""#,
            ),
            (
                "fabrica",
                r#"test "$*" = 'run --repo acme/demo'
test -f cloned
test "$FABRICA_REPO" = acme/demo
test "$FABRICA_GITHUB_READ_APP_ID" = 5
test -f "$FABRICA_GITHUB_READ_APP_KEY_FILE"
if test -n "${COPILOT_GITHUB_TOKEN:-}"; then
  test -z "${COPILOT_HOME:-}"
else
  test -f "$COPILOT_HOME/settings.json"
fi
printf '%s\n' "$PWD" "$FABRICA_AGENT_APP_ID" "$FABRICA_AGENT_APP_KEY_FILE" "$FABRICA_TRUSTED_AGENT_LOGINS""#,
            ),
        ] {
            write_exec_script(&bin, tool, &format!("#!/bin/sh\nset -eu\n{script}\n"));
        }
        let blocks: Vec<_> = text
            .split("```sh\n")
            .skip(1)
            .map(|s| s.split_once("```").unwrap().0)
            .collect();
        assert_eq!(blocks.len(), 3, "{text}");
        let mut checkouts = std::collections::BTreeSet::new();
        for (id, block) in ids.into_iter().zip(blocks) {
            let mut shell = Command::new("sh");
            shell
                .env_clear()
                .current_dir(dir)
                .env("HOME", dir)
                .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
                .args(["-c", block]);
            if headless {
                assert!(!shell.output().unwrap().status.success());
                shell.env("COPILOT_GITHUB_TOKEN", "fixture-headless");
            }
            let out = shell.output().unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            let output = String::from_utf8(out.stdout).unwrap();
            let lines: Vec<_> = output.lines().collect();
            assert_eq!(lines.len(), 4);
            assert!(checkouts.insert(lines[0].to_string()));
            assert_eq!(lines[1], id.to_string());
            assert_eq!(
                Path::new(lines[2]),
                dir.join(format!(
                    "fabrica/pools/shared/agent's ${}.pem",
                    APPS[id - 1]
                ))
            );
            let peers = ids
                .into_iter()
                .filter(|i| *i != id)
                .map(|i| format!("team-{}[bot]", APPS[i - 1]))
                .collect::<Vec<_>>();
            assert_eq!(lines[3], peers.join(","));
        }
    }

    #[test]
    fn resumed_handoff_rechecks_protection_and_all_doctors_before_printing_selected_blocks() {
        let temp = tempdir().unwrap();
        let dir = temp.path();
        let (mut cmd, plan) = merged_with(dir, "backlog: {dependency_source: table}\n");
        provisioned(dir, &mut cmd);
        let ids = [1, 3, 4];
        fs::write(dir.join("active"), plan["rules"].to_string()).unwrap();
        let text = handoff(dir, &mut cmd, ids, Some("protection"));
        assert!(text.contains("protection"), "{text}");
        fs::write(dir.join("active"), plan["rules"].to_string()).unwrap();
        let text = handoff(dir, &mut cmd, ids, Some("carlos"));
        assert!(
            text.contains("doctor failed for carlos (rulesets_audit)"),
            "{text}"
        );
        let text = handoff(dir, &mut cmd, ids, None);
        assert!(text.contains("checks: write granted"), "{text}");
        assert!(text.contains("statuses: read granted"), "{text}");
        execute_blocks(dir, &text, ids, false);
        fs::write(dir.join("legacy-grants"), "").unwrap();
        let text = handoff(dir, &mut cmd, ids, None);
        assert!(text.contains("checks: write missing") && text.contains("statuses: read missing"));
        assert!(
            text.contains("optional") && text.contains("publication skipped"),
            "{text}"
        );
        let context = text
            .split_once("read-only readonly (")
            .unwrap()
            .1
            .split_once("Decline broader changes.")
            .unwrap()
            .0;
        assert!(context.contains("statuses: read missing") && !context.contains("checks: write"));
        assert!(
            context.contains("/organizations/app-owners/settings/apps/team-readonly/permissions")
        );
        assert!(context.contains("/organizations/acme/settings/installations/5"));
        assert!(text.contains("Launch ready") && !text.contains("Proceed with only"));
        assert!(
            !fs::read_to_string(dir.join("calls"))
                .unwrap()
                .contains("POST /repos/")
        );
    }

    #[test]
    fn handoff_groups_redacted_doctor_warnings_even_when_a_required_check_fails() {
        let temp = tempdir().unwrap();
        let dir = temp.path();
        let (mut cmd, plan) = merged_with(
            dir,
            "backlog: {dependency_source: table}\nmodels: {implementation: gpt-synthetic-operator-secret, review: gpt-test}\n",
        );
        provisioned(dir, &mut cmd);
        fs::write(dir.join("active"), plan["rules"].to_string()).unwrap();
        fs::write(dir.join("legacy-grants"), "").unwrap();
        let ids = [1, 3, 4];
        for failure in [None, Some("carlos")] {
            let text = handoff(dir, &mut cmd, ids, failure);
            let diagnostics = if failure.is_some() {
                assert!(text.contains("doctor failed for carlos (rulesets_audit)"));
                text.as_str()
            } else {
                let (before, launch) = text.split_once("Launch ready").unwrap();
                assert!(!launch.contains("doctor warning"));
                execute_blocks(dir, launch, ids, false);
                before
            };
            for (check, detail) in [
                ("read_only_github_credential", "statuses: read missing"),
                ("model_diversity", "gpt-[REDACTED]"),
            ] {
                assert_eq!(diagnostics.matches(&format!("({check})")).count(), 1);
                assert!(diagnostics.lines().any(|line| {
                    line.starts_with(&format!(
                        "doctor warning for alejandro, carlos, fernanda ({check}):"
                    )) && line.contains(detail)
                }));
            }
            for id in ids {
                let name = APPS[id - 1];
                assert!(diagnostics.contains(&format!(
                    "doctor warning for {name} (checks_write): @team-{name}[bot]: checks: write missing"
                )));
            }
        }
    }

    #[test]
    fn required_upgrade_waits_for_effective_grants_then_rechecks_without_app_writes() {
        let temp = tempdir().unwrap();
        let dir = temp.path();
        let (mut cmd, plan) = merged_config(
            dir,
            "  github_check_runs: {mode: enforce}\n",
            "backlog: {dependency_source: table}\n",
        );
        provisioned(dir, &mut cmd);
        fs::write(dir.join("active"), plan["rules"].to_string()).unwrap();
        let pool = dir.join("fabrica/pools/shared/pool.json");
        let before = fs::read(&pool).unwrap();
        let ids = [1, 3, 4];
        fs::write(dir.join("legacy-grants"), "").unwrap();
        let text = handoff(dir, &mut cmd, ids, Some("required"));
        assert!(
            text.contains("checks: write missing; required (enforce)")
                && text.contains("team-carlos/permissions"),
            "{text}"
        );
        let text = handoff(dir, &mut cmd, ids, Some("approval"));
        assert!(
            text.contains("pending or declined")
                && text.contains("/organizations/acme/settings/installations/3"),
            "{text}"
        );
        assert!(!text.contains("team-carlos/permissions") && !text.contains("Proceed with only"));
        fs::remove_file(dir.join("legacy-grants")).unwrap();
        let text = handoff(dir, &mut cmd, ids, Some("probe"));
        assert!(
            text.contains("inconclusive") && !text.contains("checks: write missing"),
            "{text}"
        );
        let text = handoff(dir, &mut cmd, ids, Some("revoked"));
        assert!(
            text.contains("doctor failed for carlos (checks_write)"),
            "{text}"
        );
        for _ in 0..2 {
            let text = handoff(dir, &mut cmd, ids, None);
            assert!(text.contains("Launch ready") && !text.contains("Proceed with only"));
            assert_eq!(text.matches("checks: write granted").count(), 3);
            assert_eq!(text.matches("statuses: read granted").count(), 4);
            assert!(!text.contains("/settings/installations/"));
        }
        assert_eq!(fs::read(pool).unwrap(), before);
        assert!(
            !fs::read_to_string(dir.join("calls"))
                .unwrap()
                .contains("POST /repos/")
        );
    }

    #[test]
    fn disabled_features_do_not_prompt_legacy_apps_for_upgrades() {
        let temp = tempdir().unwrap();
        let dir = temp.path();
        let (mut cmd, plan) = merged_config(
            dir,
            "  github_check_runs: {mode: off}\n  include_commit_statuses: false\n",
            "backlog: {dependency_source: table}\n",
        );
        provisioned(dir, &mut cmd);
        fs::write(dir.join("active"), plan["rules"].to_string()).unwrap();
        fs::write(dir.join("legacy-grants"), "").unwrap();
        fs::write(dir.join("statuses-disabled"), "").unwrap();
        let text = handoff(dir, &mut cmd, [1, 2, 3], None);
        assert!(text.contains("Launch ready"));
        assert!(
            !text.contains("checks: write missing") && !text.contains("statuses: read missing")
        );
        assert!(!text.contains("/permissions") && !text.contains("/settings/installations/"));
    }

    #[test]
    fn handoff_requires_a_readable_pinned_backlog_and_resumes_after_manual_repair() {
        let temp = tempdir().unwrap();
        let dir = temp.path();
        // Exercise final validation independently of the earlier native backfill preview.
        let (mut cmd, plan) = merged_with(dir, "backlog: {dependency_source: table}\n");
        provisioned(dir, &mut cmd);
        fs::write(dir.join("active"), plan["rules"].to_string()).unwrap();
        let ids = [1, 2, 3];
        cmd.env("DENY_BACKLOG_READ", "1");
        let text = handoff(dir, &mut cmd, ids, Some("backlog"));
        assert!(
            text.contains("acme/demo#7") && text.contains("Issues read"),
            "{text}"
        );
        cmd.env_remove("DENY_BACKLOG_READ");

        let set_body = |body: &str| {
            let issue = json!({"number":7,"title":"Backlog","state":"open","body":body});
            fs::write(dir.join("backlog-issue"), issue.to_string()).unwrap();
        };
        set_body(&STARTER_BACKLOG_ISSUE_BODY.replacen("---", "fixture-private-body", 1));
        let text = handoff(dir, &mut cmd, ids, Some("backlog"));
        assert!(
            text.contains("acme/demo#7")
                && text.contains("invalid_separator_row")
                && text.contains("repair"),
            "{text}"
        );

        for body in [
            STARTER_BACKLOG_ISSUE_BODY.to_owned(),
            format!("{STARTER_BACKLOG_ISSUE_BODY}| fixture-malformed-row | too few cells |\n"),
        ] {
            set_body(&body);
            let text = handoff(dir, &mut cmd, ids, None);
            assert!(text.contains("Launch ready"), "{text}");
            assert_eq!(text.matches("```sh").count(), ids.len());
        }
        let calls = fs::read_to_string(dir.join("calls")).unwrap();
        assert_eq!(calls.matches("GET /repos/acme/demo/issues/7 ").count(), 4);
        assert!(!calls.contains("PATCH ") && !calls.contains("POST /repos/"));
    }

    #[test]
    fn governance_requires_separate_consent_and_verifies_activation_before_noop_rerun() {
        let temp = tempdir().unwrap();
        let dir = temp.path();
        let (mut cmd, plan) = merged(dir);
        fs::write(dir.join("after"), plan["rules"].to_string()).unwrap();
        let text = run(&mut cmd, "y\nno\n", false);
        assert!(
            text.contains("fabrica-default-branch") && text.contains("rerun `fabrica onboard`"),
            "{text}"
        );
        assert!(!dir.join("active").exists());
        let text = run(&mut cmd, "y\nyes\nlater\n", true);
        assert!(text.contains("Governance verified"), "{text}");
        let calls = fs::read_to_string(dir.join("calls")).unwrap();
        let (_, after) = calls.split_once("POST /repos/acme/demo/rulesets ").unwrap();
        assert!(after.contains(&plan.to_string()), "{after}");
        assert!(after.contains("/git/blobs/") && after.contains("/rules/branches/trunk?"));
        assert!(after.contains(&format!("/codeowners/errors?ref={}", "a".repeat(40))));
        let text = run(&mut cmd, "y\nlater\n", true);
        assert!(
            text.contains("Governance verified") && !text.contains("Create and activate"),
            "{text}"
        );
        assert!(text.contains("Rulesets: already effective"), "{text}");
        assert!(text.contains("Check Runs: pending") && text.contains("mode=auto"));
        assert!(text.contains("dependency_source=merged") && text.contains("blocked_by supported"));
        assert!(text.contains("Draft PRs: runtime") && text.contains("wait_for_ci=true"));
        assert!(!text.contains("Apply only"));
        let calls = fs::read_to_string(dir.join("calls")).unwrap();
        assert_eq!(calls.matches("POST /repos/").count(), 1);
        assert!(!calls.contains("PUT ") && !calls.contains("PATCH "));
    }

    #[test]
    fn legacy_preview_preserves_explicit_opt_outs_and_skips_native_probe() {
        let dir = tempdir().unwrap();
        let mut cmd = checkout(dir.path());
        cmd.arg("--stdin");
        let yaml = "version: 1
backlog: {dependency_source: table}
decomposition: {native_sub_issues: false}
checks: {local_command: custom, github_check_runs: {mode: off}, include_commit_statuses: false}
review: {draft_pr_lifecycle: false, request_human_reviewers: off, auto_apply_peer_suggestions: false}
merge: {require_human_paths: [.github/CODEOWNERS]}
# Fabrica required CI contexts: []
";
        snapshot(
            dir.path(),
            "tree",
            &[
                json!({"path":".fabrica/config.yml","content":yaml}),
                json!({"path":".github/CODEOWNERS","content":"/.github/CODEOWNERS @acme/team\n"}),
            ],
        );
        let text = run(&mut cmd, "y\nno\n", false);
        for feature in [
            "Native dependencies",
            "Sub-issues",
            "Check Runs",
            "Commit Statuses",
            "Draft PRs",
            "Human review requests",
            "Peer suggestion auto-apply",
        ] {
            assert!(
                text.contains(&format!("{feature}: explicitly disabled")),
                "{text}"
            );
        }

        assert!(
            text.contains("preserve .fabrica/config.yml") && text.contains("no changes made"),
            "{text}"
        );
        let calls = fs::read_to_string(dir.path().join("calls")).unwrap();
        assert!(!calls.contains("blockedBy") && !calls.contains("POST /repos/"));
    }

    #[test]
    fn preview_uses_merged_review_policy_and_rejects_unsupported_merge_without_writes() {
        let dir = tempdir().unwrap();
        let mut cmd = checkout(dir.path());
        cmd.arg("--stdin");
        let yaml = "version: 1
checks: {local_command: custom, github_check_runs: {mode: enforce}}
review: {wait_for_ci: false, request_human_reviewers: handoff_only, required_approvals: 1}
merge: {mode: merge_queue, strategy: squash, require_human_paths: [.github/CODEOWNERS]}
# Fabrica required CI contexts: []
";
        snapshot(
            dir.path(),
            "tree",
            &[
                json!({"path":".fabrica/config.yml","content":yaml}),
                json!({"path":".github/CODEOWNERS","content":"/.github/CODEOWNERS @acme/team\n"}),
            ],
        );
        let local = dir.path().join("repo/.fabrica");
        fs::create_dir(&local).unwrap();
        fs::write(
            local.join("config.yml"),
            "version: 1\nreview: {draft_pr_lifecycle: false}\n",
        )
        .unwrap();
        let text = run(&mut cmd, "y\ny\n", false);
        for expected in [
            "wait_for_ci=false",
            "handoff_only",
            "mode=enforce",
            "merge_queue is not supported",
            "preserve .fabrica/config.yml",
        ] {
            assert!(text.contains(expected), "{text}");
        }
        assert!(!text.contains("Apply only"));
        assert!(
            fs::read_to_string(dir.path().join("calls"))
                .unwrap()
                .lines()
                .all(preview_read)
        );
    }

    #[test]
    fn dependency_preview_distinguishes_unsupported_from_unknown_and_respects_native_only() {
        for source in ["native", "merged"] {
            let dir = tempdir().unwrap();
            let root = dir.path();
            let (mut cmd, _) =
                merged_with(root, &format!("backlog: {{dependency_source: {source}}}\n"));
            install_fake_cli_tools(root, false, &root.join("calls"));
            let text = run(&mut cmd, "y\nno\n", false);
            assert!(text.contains("Native dependencies: unavailable"), "{text}");
            assert_eq!(text.contains("fall back to table"), source == "merged");
            assert_eq!(
                text.contains("native requires blocked_by"),
                source == "native"
            );
            assert_eq!(text.contains("Create and activate"), source == "merged");
            cmd.env("DENY_PROBE", "1");
            let text = run(&mut cmd, "y\nno\n", false);
            assert!(text.contains("blocked_by access unknown"), "{text}");
            assert!(!text.contains("Create and activate"));
            assert!(
                !text.contains("fall back to table") && !text.contains("fixture-private-error")
            );
            assert!(
                !fs::read_to_string(root.join("calls"))
                    .unwrap()
                    .contains("POST /repos/")
            );
        }
    }

    fn dependency_states(linked: bool) -> String {
        let issue = |nodes: Vec<Value>| {
            json!({"__typename":"Issue","state":"OPEN",
            "blockedBy":{"totalCount":nodes.len(),"pageInfo":{"hasNextPage":false},"nodes":nodes}})
        };
        let blockers = if linked {
            vec![json!({"number":10,"state":"OPEN","repository":{"nameWithOwner":"acme/demo"}})]
        } else {
            vec![]
        };
        json!({"data":{"repository":{"i10":issue(vec![]),"i11":issue(blockers),"i12":issue(vec![])}}}).to_string()
    }

    #[test]
    fn dependency_backfill_confirms_configured_issue_verifies_and_reruns_without_writes() {
        let temp = tempdir().unwrap();
        let dir = temp.path();
        let (mut cmd, plan) = merged_with(dir, "backlog: {issue: 8}\n");
        fs::write(dir.join("active"), plan["rules"].to_string()).unwrap();
        fs::write(dir.join("after-link"), dependency_states(true)).unwrap();
        for answer in ["", "\n", "no\n", "cancel\n"] {
            let text = run(&mut cmd, &format!("y\n{answer}"), false);
            assert!(
                text.contains("acme/demo#8") && text.contains("#11 <- #10"),
                "{text}"
            );
            assert!(!text.contains("Dependency backfill verified"));
        }
        let text = run(&mut cmd, "y\nyes\nlater\n", true);
        assert!(text.contains("Dependency backfill verified"), "{text}");
        let text = run(&mut cmd, "y\nlater\n", true);
        assert!(
            text.contains("[ALREADY_EXISTS] #11 <- #10") && !text.contains("Create only"),
            "{text}"
        );
        let calls = fs::read_to_string(dir.join("calls")).unwrap();
        let writes: Vec<_> = calls.lines().filter(|l| !preview_read(l)).collect();
        assert_eq!(writes.len(), 1, "{writes:?}");
        assert!(
            writes[0].contains("POST /repos/acme/demo/issues/11/dependencies/blocked_by")
                && writes[0].contains("\"issue_id\":90010")
        );
        assert!(!calls.contains("/issues/7") && !calls.contains("/issues?"));
    }

    const CHILD: &str = "| 11 | #11 Child | backlog | | Waiting | #10 |\n";
    const SECOND: &str = "| 12 | #12 Second | backlog | | Waiting | #10 |\n";

    #[test]
    fn repository_consent_only_pins_the_backlog_and_merged_can_defer_backfill() {
        let temp = tempdir().unwrap();
        let dir = temp.path();
        let (mut cmd, plan) = merged_with(dir, "");
        fs::write(dir.join("active"), plan["rules"].to_string()).unwrap();
        fs::write(dir.join("backlog"), "").unwrap();
        let text = run(&mut cmd, "y\nyes\n", false);
        assert!(
            dir.join("pinned").exists() && text.contains("Create only"),
            "{text}"
        );
        let text = run(&mut cmd, "y\nskip\nlater\n", true);
        assert!(
            text.contains("backfill deferred") && text.contains("Governance verified"),
            "{text}"
        );
        cmd.env("DENY_BACKLOG_READ", "1");
        let text = run(&mut cmd, "y\nyes\n", false);
        assert!(
            text.contains("Issues read access") && !text.contains("fixture-private-error"),
            "{text}"
        );
        assert!(
            !fs::read_to_string(dir.join("calls"))
                .unwrap()
                .contains("/dependencies/blocked_by")
        );
    }

    #[test]
    fn native_mode_does_not_claim_readiness_with_skipped_prerequisites() {
        let temp = tempdir().unwrap();
        let dir = temp.path();
        let (mut cmd, plan) = merged_with(dir, "backlog: {dependency_source: native}\n");
        fs::write(dir.join("active"), plan["rules"].to_string()).unwrap();
        fs::write(
            dir.join("backlog-issue"),
            backlog_issue("| 10 | #10 Self | backlog | | | #10 |\n"),
        )
        .unwrap();
        let text = run(&mut cmd, "y\nlater\n", false);
        assert!(
            text.contains("[SKIPPED] #10 <- #10") && text.contains("resolve skipped entries"),
            "{text}"
        );
        assert!(!text.contains("Dependency backfill verified") && !text.contains("Create only"));
        assert!(
            fs::read_to_string(dir.join("calls"))
                .unwrap()
                .lines()
                .all(preview_read)
        );
    }

    #[test]
    fn dependency_consent_does_not_cover_changed_backlog_graph_or_default_head() {
        for change in ["backlog", "graph", "head"] {
            let temp = tempdir().unwrap();
            let dir = temp.path();
            let (mut cmd, _) = merged_with(dir, "");
            fs::write(dir.join("backlog-issue"), backlog_issue(CHILD)).unwrap();
            fs::write(dir.join("states"), dependency_states(false)).unwrap();
            match change {
                "backlog" => fs::write(
                    dir.join("next-backlog"),
                    backlog_issue(&format!("{CHILD}{SECOND}")),
                )
                .unwrap(),
                "graph" => fs::write(dir.join("next-states"), dependency_states(true)).unwrap(),
                _ => {
                    cmd.env("MOVE_HEAD", "1");
                }
            }
            let text = run(&mut cmd, "y\nyes\n", false);
            assert!(
                text.contains("#11 <- #10") && text.contains("changed since preview"),
                "{text}"
            );
            assert!(
                fs::read_to_string(dir.join("calls"))
                    .unwrap()
                    .lines()
                    .all(preview_read)
            );
        }
    }

    #[test]
    fn dependency_backfill_reports_invalid_entries_partial_failure_and_missing_readback() {
        let temp = tempdir().unwrap();
        let dir = temp.path();
        let (mut cmd, _) = merged_with(dir, "");
        let rows = format!(
            "{CHILD}{SECOND}| 13 | #13 Bad | backlog | | | TBD |\n| 10 | #10 Self | backlog | | | #10 |\n"
        );
        fs::write(dir.join("backlog-issue"), backlog_issue(&rows)).unwrap();
        fs::write(dir.join("states"), dependency_states(false)).unwrap();
        fs::write(dir.join("after-link"), dependency_states(true)).unwrap();
        let text = run(&mut cmd, "y\nyes\n", false);
        for expected in [
            "#13",
            "invalid_prerequisite",
            "[SKIPPED] #10 <- #10",
            "[VERIFIED] #11 <- #10",
            "[FAILED] #12 <- #10",
            "Issues write",
        ] {
            assert!(text.contains(expected), "{text}");
        }
        assert!(
            !text.contains("fixture-private-error")
                && !text.contains("Dependency backfill verified")
        );
        let calls = fs::read_to_string(dir.join("calls")).unwrap();
        assert_eq!(calls.matches("/dependencies/blocked_by").count(), 2);
        assert!(!calls.contains("PATCH ") && !calls.contains("DELETE "));

        fs::remove_file(dir.join("linked")).unwrap();
        fs::remove_file(dir.join("after-link")).unwrap();
        fs::write(dir.join("backlog-issue"), backlog_issue(CHILD)).unwrap();
        let text = run(&mut cmd, "y\nyes\n", false);
        assert!(
            text.contains("[UNVERIFIED] #11 <- #10")
                && !text.contains("Dependency backfill verified"),
            "{text}"
        );
    }

    #[test]
    fn decomposition_label_upgrade_requires_consent_and_preserves_existing_setup() {
        let temp = tempdir().unwrap();
        let dir = temp.path();
        fs::write(dir.join("backlog-issue"), backlog_issue("")).unwrap();
        let (mut cmd, plan) = merged_with(dir, "decomposition: {mode: off}\n");
        fs::write(dir.join("active"), plan["rules"].to_string()).unwrap();
        let labels = dir.join("labels");
        let existing = r#"{"name":"fabrica:backlog"}
{"name":"fabrica:pending"}
{"name":"Needs-Review","color":"abcdef","description":"Team review"}
{"name":"needs-clarification"}
{"name":"needs-human"}
{"name":"needs-triage"}
{"name":"require-human-merge"}
{"name":"blocked"}
"#;
        fs::write(&labels, existing).unwrap();

        let text = run(&mut cmd, "y\nno\n", false);
        assert!(text.contains("create label: needs-decomposition"), "{text}");
        assert_eq!(text.matches("create label:").count(), 1);
        assert!(text.contains("no changes made"));
        assert_eq!(fs::read_to_string(&labels).unwrap(), existing);
        let calls = fs::read_to_string(dir.join("calls")).unwrap();
        assert!(calls.lines().all(preview_read));

        let text = run(&mut cmd, "y\nyes\nlater\n", true);
        assert!(text.contains("no repository file changes needed"), "{text}");
        let updated = fs::read_to_string(&labels).unwrap();
        let created: Value = serde_json::from_str(updated.strip_prefix(existing).unwrap()).unwrap();
        assert_eq!(
            created,
            json!({
                "name": "needs-decomposition",
                "color": "7057ff",
                "description": "Request agent-assisted issue decomposition"
            })
        );

        let text = run(&mut cmd, "y\nlater\n", true);
        assert!(
            text.contains("preserve label: needs-decomposition"),
            "{text}"
        );
        assert!(text.contains("decomposition is off") && text.contains("already configured"));
        assert!(!text.contains("Apply only") && !text.contains("create label:"));
        assert_eq!(fs::read_to_string(&labels).unwrap(), updated);
        let calls = fs::read_to_string(dir.join("calls")).unwrap();
        let writes: Vec<_> = calls.lines().filter(|line| !preview_read(line)).collect();
        assert_eq!(writes.len(), 1, "{writes:?}");
        assert!(writes[0].contains("POST /repos/acme/demo/labels "));
    }

    #[test]
    fn approved_split_links_and_issue_types_are_runtime_only_on_upgrade_and_rerun() {
        let dir = tempdir().unwrap();
        let (mut cmd, _) = merged_with(
            dir.path(),
            "decomposition: {mode: manual}\nbacklog: {issue_types: {enabled: true, followup_map: {bug: Defect}}}\n",
        );
        for _ in 0..2 {
            let text = run(&mut cmd, "y\nno\n", false);
            assert!(text.contains("Sub-issues: runtime"), "{text}");
            assert!(text.contains("Issue Type writes: runtime"), "{text}");
            assert!(!text.contains("update .fabrica/config.yml"));
        }
        let calls = fs::read_to_string(dir.path().join("calls")).unwrap();
        assert!(calls.lines().all(preview_read));
    }

    #[test]
    fn pending_integrations_are_not_advertised_as_supported_or_replaced() {
        let dir = tempdir().unwrap();
        let (mut cmd, _) = merged_with(
            dir.path(),
            "backlog: {backend: project_v2, project_v2: {number: 7}}\ndecomposition: {mode: manual}\n",
        );
        let text = run(&mut cmd, "y\nno\n", false);
        assert!(
            text.contains("Projects v2: unavailable") && text.contains("Sub-issues: unavailable"),
            "{text}"
        );
        assert!(!text.contains("Launch ready") && !text.contains("update .fabrica/config.yml"));
        let calls = fs::read_to_string(dir.path().join("calls")).unwrap();
        assert!(
            !calls.contains("blockedBy")
                && !calls.contains("/issues")
                && !calls.contains("POST /repos/")
        );
    }

    #[test]
    fn identity_preview_requires_distinct_peers_and_separate_consent() {
        let temp = tempdir().unwrap();
        let dir = temp.path();
        let (mut cmd, plan) = merged(dir);
        fs::write(dir.join("active"), plan["rules"].to_string()).unwrap();
        for (names, reason) in [
            ("Alejandro,Carlos", "not enough distinct"),
            ("Alejandro,alejandro,Carlos", "duplicate"),
            ("Alejandro,Bea,Carlos", "unknown"),
        ] {
            let text = run(&mut cmd, &format!("y\nshared\n{names}\n"), false);
            assert!(text.contains(reason), "{text}");
        }
        let text = run(
            &mut cmd,
            "y\nrepository\nAlejandro, Carlos, Fernanda\nno\n",
            false,
        );
        for expected in [
            "Governance verified",
            "acme-demo-alejandro",
            "acme-demo-carlos",
            "acme-demo-fernanda",
            "acme-demo-readonly",
            "Copilot",
            "cancelled",
            "rerun `fabrica onboard`",
        ] {
            assert!(text.contains(expected), "{text}");
        }
        assert!(!text.contains("acme-demo-beatriz") && !text.contains("127.0.0.1"));
        assert!(!dir.join("fabrica").exists());
    }

    #[test]
    fn governance_plans_only_missing_controls_and_rechecks_manual_repairs() {
        let temp = tempdir().unwrap();
        let dir = temp.path();
        let (mut cmd, mut policy) = merged(dir);
        policy["id"] = json!(42);
        policy["source_type"] = json!("Repository");
        policy["bypass_actors"] = json!([{"actor_type":"Team","actor_id":77}]);
        let rules = &mut policy["rules"];
        rules[3]["parameters"]["required_approving_review_count"] = json!(1);
        rules[3]["parameters"]["require_last_push_approval"] = json!(false);
        rules[4]["parameters"]["required_status_checks"] = json!([
            {"context":"build","integration_id":17}, {"context":"extra"}
        ]);
        rules.as_array_mut().unwrap().remove(1);
        rules
            .as_array_mut()
            .unwrap()
            .push(json!({"type":"required_signatures"}));
        let parent = json!({
            "id":1,"name":"parent","source_type":"Organization","target":"branch","enforcement":"active",
            "conditions":{"ref_name":{"include":["~ALL"]}},
            "rules":[{"type":"pull_request","parameters":{"required_approving_review_count":3}}]
        });
        let effective = |local: &Value| {
            let mut rules = local["rules"].as_array().unwrap().clone();
            rules.push(parent["rules"][0].clone());
            fs::write(dir.join("active"), json!(rules).to_string()).unwrap();
        };
        fs::write(dir.join("policies"), json!([policy, parent]).to_string()).unwrap();
        fs::write(dir.join("parent"), parent.to_string()).unwrap();
        fs::write(dir.join("detail"), policy.to_string()).unwrap();
        effective(&policy);

        let text = run(&mut cmd, "y\ny\n", false);
        for expected in [
            "Administrator change plan",
            "fabrica-default-branch",
            "42",
            "add non_fast_forward",
            "require_last_push_approval=false -> true",
            "required_approving_review_count=3",
            "organization administrator",
            "preserve stricter approvals",
            "integration_id=17",
            "extra",
            "append it to required_status_checks",
            "unit tests",
        ] {
            assert!(text.contains(expected), "{text}");
        }
        assert!(!text.contains("Governance verified") && !text.contains("Choose a pool"));
        assert!(!text.contains("Canonical Ruleset") && !text.contains("Create and activate"));
        assert!(!text.contains("raise to") && !text.contains("add deletion"));

        let rules = &mut policy["rules"];
        rules[2]["parameters"]["require_last_push_approval"] = json!(true);
        rules[3]["parameters"]["required_status_checks"]
            .as_array_mut()
            .unwrap()
            .push(json!({"context":"unit tests"}));
        rules
            .as_array_mut()
            .unwrap()
            .push(json!({"type":"non_fast_forward"}));
        effective(&policy);
        fs::write(dir.join("detail"), policy.to_string()).unwrap();
        fs::write(dir.join("owner-errors"), r#"{"errors":[{}]}"#).unwrap();
        let text = run(&mut cmd, "y\n", false);
        assert!(text.contains("CODEOWNERS errors") && !text.contains("Governance verified"));
        fs::remove_file(dir.join("owner-errors")).unwrap();
        let text = run(&mut cmd, "y\nlater\n", true);
        assert!(
            text.contains("Governance verified") && !text.contains("Administrator change plan")
        );
        let calls = fs::read_to_string(dir.join("calls")).unwrap();
        assert!(calls.lines().all(preview_read), "{calls}");
        assert_eq!(calls.matches("/codeowners/errors?ref=aaaaaaaa").count(), 3);
    }

    #[test]
    fn governance_routes_uncertain_policy_to_its_administrator_without_a_recipe() {
        let temp = tempdir().unwrap();
        let dir = temp.path();
        let (mut cmd, mut policy) = merged(dir);
        policy["id"] = json!(42);
        policy["source_type"] = json!("Repository");
        policy["rules"][3]["parameters"]["required_approving_review_count"] = json!(1);
        fs::write(dir.join("active"), policy["rules"].to_string()).unwrap();
        let org = json!({"id":1,"name":"parent","target":"branch","source_type":"Organization","enforcement":"active"});
        let mut custom = policy.clone();
        custom["name"] = json!("custom");
        for (summaries, detail, expected) in [
            (json!([org]), &policy, "organization administrator"),
            (json!([custom]), &custom, "custom or inherited policy"),
            (json!([policy, policy]), &policy, "ambiguous duplicate"),
            (json!([policy]), &custom, "changed during inspection"),
        ] {
            fs::write(dir.join("policies"), summaries.to_string()).unwrap();
            fs::write(dir.join("detail"), detail.to_string()).unwrap();
            let text = run(&mut cmd, "y\ny\n", false);
            assert!(
                text.contains(expected) && text.contains("raise to 2"),
                "{text}"
            );
            assert!(!text.contains("Administrator change plan") && !text.contains("Launch ready"));
        }
        fs::remove_file(dir.join("active")).unwrap();
        fs::write(dir.join("policies"), json!([org]).to_string()).unwrap();
        let text = run(&mut cmd, "y\ny\n", false);
        assert!(
            text.contains("parent") && text.contains("unreadable"),
            "{text}"
        );
        assert!(!text.contains("Canonical Ruleset") && !text.contains("Create and activate"));
        cmd.env("TEST_RULES", "denied");
        let text = run(&mut cmd, "y\ny\n", false);
        assert!(
            text.contains("administrator") && !text.contains("Governance verified"),
            "{text}"
        );
        assert!(
            fs::read_to_string(dir.join("calls"))
                .unwrap()
                .lines()
                .all(preview_read)
        );
    }

    #[test]
    fn governance_does_not_overwrite_policy_that_appears_during_confirmation() {
        let temp = tempdir().unwrap();
        let dir = temp.path();
        let (mut cmd, _) = merged(dir);
        fs::write(
            dir.join("next-policies"),
            r#"[{"id":9,"name":"fabrica-default-branch","target":"branch","source_type":"Repository","enforcement":"evaluate"}]"#,
        ).unwrap();
        let text = run(&mut cmd, "y\nyes\n", false);
        assert!(
            text.contains("Create and activate") && text.contains("changed since preview"),
            "{text}"
        );
        let calls = fs::read_to_string(dir.join("calls")).unwrap();
        assert!(!calls.contains("POST /repos/") && !calls.contains("PUT "));
    }

    #[test]
    fn governance_blocks_denied_creation_and_failed_readback() {
        let dir = tempdir().unwrap();
        let (mut cmd, plan) = merged(dir.path());
        cmd.env("TEST_WRITE_STATUS", "403");
        let text = run(&mut cmd, "y\ny\n", false);
        assert!(
            text.contains("administration: write") && text.contains("rerun `fabrica onboard`"),
            "{text}"
        );
        cmd.env_remove("TEST_WRITE_STATUS");
        let text = run(&mut cmd, "y\ny\n", false);
        assert!(
            text.contains("not active") && !text.contains("Governance verified"),
            "{text}"
        );
        let mut partial = plan["rules"].clone();
        partial[4]["parameters"]["required_status_checks"] = json!([{"context":"build"}]);
        fs::write(dir.path().join("after"), partial.to_string()).unwrap();
        let text = run(&mut cmd, "y\ny\n", false);
        assert!(
            text.contains("Missing required CI context") && !text.contains("Governance verified"),
            "{text}"
        );
        let calls = fs::read_to_string(dir.path().join("calls")).unwrap();
        assert_eq!(calls.matches("POST /repos/acme/demo/rulesets ").count(), 3);
    }

    #[test]
    fn governance_rejects_invalid_owners_unsupported_plans_and_inactive_or_inherited_drift() {
        let temp = tempdir().unwrap();
        let dir = temp.path();
        let (mut cmd, plan) = merged(dir);
        fs::write(
            dir.join("owner-errors"),
            r#"{"errors":[{"kind":"Invalid owner"}]}"#,
        )
        .unwrap();
        let text = run(&mut cmd, "y\ny\n", false);
        assert!(
            text.contains("CODEOWNERS") && text.contains("write access"),
            "{text}"
        );
        fs::remove_file(dir.join("owner-errors")).unwrap();
        cmd.env("TEST_RULES", "plan");
        assert!(run(&mut cmd, "y\ny\n", false).contains("GitHub Pro"));
        cmd.env("TEST_RULES", "empty");
        for mode in ["evaluate", "disabled"] {
            let mut policy = plan.clone();
            policy["id"] = json!(42);
            policy["source_type"] = json!("Repository");
            policy["enforcement"] = json!(mode);
            fs::write(dir.join("policies"), json!([policy]).to_string()).unwrap();
            fs::write(dir.join("detail"), policy.to_string()).unwrap();
            let text = run(&mut cmd, "y\ny\n", false);
            assert!(!text.contains("Canonical Ruleset") && !text.contains("Create and activate"));
            assert!(
                text.contains(mode)
                    && text.contains("activate only after review")
                    && !text.contains("Governance verified"),
                "{text}"
            );
        }
        let mut rules = plan["rules"].clone();
        rules.as_array_mut().unwrap().push(json!({
            "type":"pull_request", "ruleset_source_type":"Organization",
            "parameters":{"allowed_merge_methods":["squash"],"required_approving_review_count":3}
        }));
        rules[4]["parameters"]["required_status_checks"] = json!([{"context":"build"}]);
        fs::write(dir.join("active"), rules.to_string()).unwrap();
        fs::write(dir.join("policies"), r#"[{"id":1,"name":"org","target":"branch","source_type":"Organization","enforcement":"active"}]"#).unwrap();
        let text = run(&mut cmd, "y\ny\n", false);
        for expected in [
            "allowed_merge_methods",
            "required_approving_review_count=3",
            "Missing required CI context",
            "rerun `fabrica onboard`",
        ] {
            assert!(text.contains(expected), "{text}");
        }
        assert!(!text.contains("Governance verified"));
        let mut pinned = plan["rules"].clone();
        pinned[4]["parameters"]["required_status_checks"]
            .as_array_mut()
            .unwrap()
            .push(json!({"context":"fabrica/local-check","integration_id":19}));
        fs::write(dir.join("active"), pinned.to_string()).unwrap();
        assert!(run(&mut cmd, "y\n", false).contains("pins integration_id"));
        let calls = fs::read_to_string(dir.join("calls")).unwrap();
        assert!(!calls.contains("POST /repos/") && !calls.contains("PUT "));
    }

    #[test]
    fn eof_secrets_and_a_changed_default_head_never_authorize_writes() {
        let dir = tempdir().unwrap();
        let mut cmd = checkout(dir.path());
        cmd.arg("--stdin")
            .env("TEST_FRESH", "1")
            .env("TEST_RULES", "empty");
        assert!(run(&mut cmd, CHOICES, false).contains("input ended"));
        let answers = format!("{CHOICES}yes\n");
        assert!(
            run(
                &mut cmd,
                &answers.replace("cargo test", "synthetic-operator-secret"),
                false
            )
            .contains("remove secrets")
        );
        cmd.env("MOVE_HEAD", "1");
        assert!(run(&mut cmd, &answers, false).contains("changed since preview"));
        let calls = fs::read_to_string(dir.path().join("calls")).unwrap();
        assert!(calls.lines().all(preview_read));
    }

    fn preview_read(line: &str) -> bool {
        line.starts_with("api --include --method GET ")
            || (line.contains("POST /graphql")
                && (line.contains("isPinned") || line.contains("blockedBy"))
                && !line.contains("mutation"))
    }

    #[test]
    fn setup_rechecks_rules_before_writing() {
        let dir = tempdir().unwrap();
        let mut cmd = checkout(dir.path());
        cmd.arg("--stdin").env("TEST_FRESH", "1");
        fs::write(dir.path().join("next-rules"), r#"[{"type":"deletion"}]"#).unwrap();
        let text = run(&mut cmd, &format!("{CHOICES}yes\n"), false);
        assert!(text.contains("changed since preview"), "{text}");
        assert!(
            fs::read_to_string(dir.path().join("calls"))
                .unwrap()
                .lines()
                .all(preview_read)
        );
    }

    #[test]
    fn lost_issue_response_is_reconciled_before_pinning_without_another_create() {
        let dir = tempdir().unwrap();
        let mut cmd = checkout(dir.path());
        cmd.arg("--stdin")
            .env("TEST_FRESH", "1")
            .env("TEST_RULES", "empty")
            .env("LOST_ISSUE_RESPONSE", "1");
        let answers = format!("{CHOICES}yes\n");
        let text = run(&mut cmd, &answers, false);
        assert!(text.contains("Issues write access") && !dir.path().join("branch").exists());
        cmd.env_remove("LOST_ISSUE_RESPONSE");
        let text = run(&mut cmd, &answers, true);
        assert!(text.contains("pin Backlog Issue #7") && text.contains("/pull/24"));
        let calls = fs::read_to_string(dir.path().join("calls")).unwrap();
        assert_eq!(calls.matches("POST /repos/acme/demo/issues ").count(), 1);
        assert_eq!(calls.matches("issue pin 7 ").count(), 1);
    }

    #[test]
    fn confirmed_setup_reuses_a_partial_branch_then_pr_and_stops_after_merge() {
        let temp = tempdir().unwrap();
        let dir = temp.path();
        let root = dir.join("repo");
        let mut cmd = checkout(dir);
        cmd.arg("--stdin")
            .env("TEST_FRESH", "1")
            .env("TEST_RULES", "empty")
            .env("DENY_PR", "1");
        let before = git(&root, &["status", "--porcelain"]);
        let text = run(&mut cmd, &format!("{CHOICES}yes\n"), false);
        assert!(
            text.contains("fabrica/onboard") && text.contains("rerun `fabrica onboard`"),
            "{text}"
        );
        assert!(dir.join("pinned").exists());
        let changes: Value =
            serde_json::from_slice(&fs::read(dir.join("changes")).unwrap()).unwrap();
        assert_eq!(changes["base_tree"], "c".repeat(40));
        let files = changes["tree"].as_array().unwrap();
        assert_eq!(files.len(), 7);
        let content = |path: &str| {
            files.iter().find(|f| f["path"] == path).unwrap()["content"]
                .as_str()
                .unwrap()
        };
        assert!(content("AGENTS.md").contains("Fabrica"));
        assert!(content(".github/CODEOWNERS").contains("/tools/check @acme/team"));
        let yaml = content(".fabrica/config.yml");
        assert!(yaml.contains("unit tests"));
        assert!(
            !yaml.contains("server_first")
                && !yaml.contains("auto_merge")
                && !yaml.contains("merge_queue")
        );
        let cfg = fabrica_core::config::FabricaConfig::load_from_yaml_str(
            Some(yaml),
            &fabrica_core::config::EnvOverrides::default(),
            &fabrica_core::config::CliOverrides::default(),
        )
        .unwrap();
        assert_eq!(cfg.checks.local_command.as_deref(), Some("cargo test"));
        assert_eq!(
            cfg.decomposition.mode,
            fabrica_core::config::DecompositionMode::Off
        );
        assert_eq!(cfg.review.required_approvals, 2);
        assert_eq!(
            cfg.merge.strategy,
            fabrica_core::config::MergeStrategy::Rebase
        );
        assert!(
            cfg.merge
                .require_human_paths
                .contains(&".github/CODEOWNERS".to_owned())
        );
        let commit: Value =
            serde_json::from_slice(&fs::read(dir.join("new-commit")).unwrap()).unwrap();
        assert_eq!(commit["parents"], json!(["a".repeat(40)]));
        fs::write(dir.join("commit"), json!({"message":commit["message"], "parents":[{"sha":"a".repeat(40)}],"tree":{"sha":commit["tree"]}}).to_string()).unwrap();
        snapshot(dir, "pending", files);
        cmd.env_remove("DENY_PR");
        for answers in ["yes\nyes\n", "yes\n"] {
            let text = run(&mut cmd, answers, true);
            assert!(
                text.contains("/pull/24") && text.contains("rerun `fabrica onboard`"),
                "{text}"
            );
            assert!(!text.contains("Local check command"));
            assert!(!text.contains("Governance verified"));
            assert!(text.contains("Setup PR pending"), "{text}");
        }
        assert!(
            !fs::read_to_string(dir.join("calls"))
                .unwrap()
                .contains("/codeowners/errors")
        );
        fs::copy(dir.join("pending"), dir.join("tree")).unwrap();
        fs::remove_file(dir.join("pr")).unwrap();
        let policy = build_default_branch_ruleset(
            &cfg,
            &RulesetOptions {
                required_checks: vec!["build".into(), "unit tests".into()],
                ..RulesetOptions::default()
            },
        )
        .unwrap();
        fs::write(dir.join("active"), policy.as_json()["rules"].to_string()).unwrap();
        let text = run(&mut cmd, "yes\nlater\n", true);
        assert!(
            text.contains("already configured")
                && text.contains("Governance verified")
                && text.contains("No missing valid links"),
            "{text}"
        );
        assert_eq!(before, git(&root, &["status", "--porcelain"]));
        assert_eq!(git(&root, &["show", ":notes"]), b"staged");
        assert_eq!(
            fs::read_to_string(root.join("notes")).unwrap(),
            "unrelated edit"
        );
        let calls = fs::read_to_string(dir.join("calls")).unwrap();
        for (route, count) in [
            ("issues", 1),
            ("git/trees", 1),
            ("git/commits", 1),
            ("git/refs", 1),
            ("pulls", 2),
            ("labels", ADR_0002_LABELS.len()),
        ] {
            assert_eq!(
                calls
                    .matches(&format!("POST /repos/acme/demo/{route} "))
                    .count(),
                count,
                "{route}"
            );
        }
        assert!(
            calls.contains("\"base\":\"trunk\"")
                && calls.contains("\"ref\":\"refs/heads/fabrica/onboard\"")
        );
        assert!(
            !calls.contains("/merge ")
                && !calls.contains("/rulesets")
                && !calls.contains("notes")
                && !calls.contains("/dependencies/blocked_by")
        );
        provisioned(dir, &mut cmd);
        cmd.env_remove("COPILOT_HOME")
            .env("COPILOT_GITHUB_TOKEN", "fixture-copilot");
        let ids = [1, 2, 3];
        let text = handoff(dir, &mut cmd, ids, None);
        execute_blocks(dir, &text, ids, true);
        assert_eq!(before, git(&root, &["status", "--porcelain"]));
    }

    #[test]
    fn pending_index_upgrade_is_confirmed_create_only_and_repeatable() {
        let temp = tempdir().unwrap();
        let dir = temp.path();
        let (mut cmd, plan) = merged(dir);
        fs::write(dir.join("active"), plan["rules"].to_string()).unwrap();
        let labels = dir.join("labels");
        let old = fs::read_to_string(&labels)
            .unwrap()
            .lines()
            .filter(|line| !line.contains("fabrica:pending"))
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&labels, format!("{old}\n")).unwrap();
        let preview = run(&mut cmd, "yes\nno\n", false);
        assert!(
            preview.contains("create label: fabrica:pending"),
            "{preview}"
        );
        assert_eq!(fs::read_to_string(&labels).unwrap(), format!("{old}\n"));
        run(&mut cmd, "yes\nyes\nlater\n", true);
        assert!(
            fs::read_to_string(&labels)
                .unwrap()
                .contains("fabrica:pending")
        );
        let custom = format!(
            "{old}\n{}\n",
            json!({"name":"Fabrica:Pending","color":"abcdef","description":"custom"})
        );
        fs::write(&labels, &custom).unwrap();
        let text = run(&mut cmd, "yes\nlater\n", true);
        assert!(text.contains("already configured"), "{text}");
        assert_eq!(fs::read_to_string(labels).unwrap(), custom);
        let calls = fs::read_to_string(dir.join("calls")).unwrap();
        assert_eq!(calls.matches("POST /repos/").count(), 1);
        assert!(!calls.contains("PATCH ") && !calls.contains("PUT "));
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
        let answers = format!("{CHOICES}no\n");
        let text = run(&mut cmd, &answers, false);
        assert_eq!(text, run(&mut cmd, &answers, false));
        for expected in [
            "Preview only",
            "acme/demo",
            "trunk",
            "@agent-alpha",
            "Repository files",
            "create .fabrica/config.yml",
            "create .github/ISSUE_TEMPLATE/work-item.yml",
            "GitHub changes",
            "create label: needs-review",
            "create label: fabrica:pending",
            "create label: needs-decomposition",
            "create and pin",
            "Pending operator steps",
            "Native GitHub preview",
            "Sub-issues: unavailable",
            "Issue Type writes: disabled",
            "CODEOWNERS: change needed",
            "Rulesets: change needed",
            "Check Runs: pending",
            "@acme/team",
            "activate",
            "at least 3",
            "cargo test",
            "unit tests",
            "/tools/check @acme/team",
            "cancelled",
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
        assert!(calls.lines().all(preview_read));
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
        let config = "version: 1\nrepo: acme/demo\nbacklog:\n  issue: 8\nchecks:\n  local_command: 'never-run-me'\nmerge:\n  strategy: squash\n  require_human_paths: [.github/CODEOWNERS]\nreview:\n  required_approvals: 2\n# Fabrica required CI contexts: []\n";
        fs::write(root.join(".fabrica/config.yml"), config).unwrap();
        fs::write(
            root.join(".github/CODEOWNERS"),
            "/.github/CODEOWNERS @acme/team\n",
        )
        .unwrap();
        let pool = dir.path().join("fabrica/pools/shared");
        fs::create_dir_all(&pool).unwrap();
        fs::write(pool.join("pool.json"), r#"{"agents":{"a":{"display_name":"A","slug_key":"a","app_id":"1","app_slug":"a","app_name":"a","bot_login":"a[bot]","key_file":"private-path","html_url":"","created_at":"2026-12-01T00:00:00Z"}}}"#).unwrap();
        snapshot(
            dir.path(),
            "tree",
            &[
                json!({"path":".fabrica/config.yml","content":config}),
                json!({"path":".github/CODEOWNERS","content":"/.github/CODEOWNERS @acme/team\n"}),
            ],
        );
        let text = run(&mut cmd, "y\nno\n", false);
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
        assert!(calls.lines().all(preview_read));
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
fn runner_lease_command(root: &std::path::Path) -> Command {
    let repo = root.join("repo");
    std::fs::create_dir(&repo).unwrap();
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(&repo)
            .status()
            .unwrap()
            .success()
    );
    install_fake_cli_tools(root, true, &root.join("calls"));
    let cfg = root.join("config.yml");
    std::fs::write(
        &cfg,
        "version: 1\nrepo: acme/demo\nlocks:\n  runner_lease_renew_interval_seconds: 1\n",
    )
    .unwrap();
    let mut cmd = fabrica_bin();
    cmd.current_dir(repo)
        .args(["run", "--once", "--config"])
        .arg(cfg)
        .env_clear()
        .env(
            "PATH",
            format!("{}:{}", root.display(), std::env::var("PATH").unwrap()),
        )
        .env("TMPDIR", root)
        .env("FABRICA_INSTANCE_LOCK_DIR", root)
        .env("GH_TOKEN", "synthetic-agent")
        .env("COPILOT_GITHUB_TOKEN", "synthetic-copilot");
    cmd
}

#[cfg(unix)]
#[test]
fn runner_lease_loss_aborts_active_poll_without_releasing_replacement() {
    let dir = tempdir().unwrap();
    let out = runner_lease_command(dir.path())
        .env("LEASE_POLL_WAIT_FOR", "rejected")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("lock.ownership_lost"), "{stderr}");
    assert!(stderr.contains("\"reason\":\"fatal_error\""), "{stderr}");
    let calls = std::fs::read_to_string(dir.path().join("calls")).unwrap();
    assert!(calls.contains("PATCH /repos/acme/demo/git/refs/fabrica/locks/runner/"));
    assert!(!calls.contains("DELETE"));
}

#[cfg(unix)]
#[test]
fn runner_lease_sigterm_releases_before_process_exit() {
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;

    let dir = tempdir().unwrap();
    // Keep the one-shot poll from claiming fixture work before the parent sends SIGTERM.
    let mut child = runner_lease_command(dir.path())
        .env("LEASE_POLL_WAIT_FOR", "signalled")
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stderr = String::new();
    for line in BufReader::new(child.stderr.take().unwrap()).lines() {
        let line = line.unwrap();
        if line.contains("runner.started") {
            assert!(
                Command::new("kill")
                    .arg("-TERM")
                    .arg(child.id().to_string())
                    .status()
                    .unwrap()
                    .success()
            );
            std::fs::write(dir.path().join("signalled"), "").unwrap();
        }
        stderr.push_str(&line);
    }
    assert!(child.wait().unwrap().success(), "{stderr}");
    assert!(stderr.contains("\"reason\":\"signal\""), "{stderr}");
    assert!(
        stderr.contains("lock.released") && stderr.contains("\"verified\":true"),
        "{stderr}"
    );
}

#[cfg(unix)]
#[test]
fn runner_lease_released_even_when_worktree_setup_fails() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let out = runner_lease_command(root)
        .arg("--workdir")
        .arg(root.join("repo"))
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("lock.acquired") && stderr.contains("lock.released"),
        "{stderr}"
    );
    assert!(stderr.contains("\"verified\":true"), "{stderr}");
    assert!(
        std::fs::read_to_string(root.join("calls"))
            .unwrap()
            .contains("DELETE /repos/acme/demo/git/refs/fabrica/locks/runner/")
    );
}

#[cfg(unix)]
#[test]
fn runner_lease_live_remote_holder_exits_78_before_work() {
    use fabrica_core::runner_lease::{RunnerLeaseIdentity, RunnerLeaseMetadata};
    let dir = tempdir().unwrap();
    let root = dir.path();
    let holder = RunnerLeaseIdentity {
        repo: "acme/demo".into(),
        agent: "agent-alpha".into(),
        run_id: "remote-run".into(),
        holder_host: "pod-2".into(),
        pid: 42,
    };
    let message =
        RunnerLeaseMetadata::new(holder, "lease".into(), chrono::DateTime::UNIX_EPOCH, 180)
            .format_message();
    for sha in ["initial", "renewed"] {
        let commit = serde_json::json!({
            "sha": sha, "message": message, "committer": {"date":"2026-12-15T11:00:00Z"}
        });
        std::fs::write(root.join(sha), commit.to_string()).unwrap();
    }
    std::fs::write(root.join("held"), "").unwrap();
    let out = runner_lease_command(root).output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(78), "{stderr}");
    assert!(stderr.contains("run_id=remote-run"), "{stderr}");
    assert!(
        stderr.contains("expires_at=2026-12-15T11:03:00"),
        "{stderr}"
    );
    assert!(!stderr.contains("runner.started"));
    assert!(!root.join("fabrica-worktrees").exists());
    assert!(
        !std::fs::read_to_string(root.join("calls"))
            .unwrap()
            .contains("DELETE")
    );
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

    for (mode, reason) in [
        ("queue", "merge_queue"),
        ("permission", "permission"),
        ("method", "merge.strategy"),
        ("unknown", "delivery"),
    ] {
        for command in ["doctor", "run"] {
            let mut check = preflight(command);
            if command == "run" {
                check.arg("--once");
            }
            let out = check.env("TEST_DELIVERY", mode).output().unwrap();
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert_eq!(out.status.code(), Some(1), "{text}");
            assert!(
                text.contains("delivery_capabilities") && text.contains(reason),
                "{text}"
            );
        }
    }
    let calls = std::fs::read_to_string(&log).unwrap();
    assert!(!calls.contains("PUT ") && !calls.contains("PATCH ") && !calls.contains("mutation "));

    std::fs::remove_file(&log).unwrap();
    let out = cmd.arg("--offline").output().unwrap();
    assert!(out.status.success());
    assert!(!log.exists());
    assert!(!String::from_utf8_lossy(&out.stdout).contains("rulesets_audit"));
    assert!(!String::from_utf8_lossy(&out.stdout).contains("delivery_capabilities"));
}

#[cfg(unix)]
mod init_backlog {
    use super::*;
    use std::fs;
    use std::path::Path;

    fn checkout(dir: &Path, origin: &str, backlog: Option<&str>) -> Command {
        install_fake_cli_tools(dir, true, &dir.join("calls"));
        let root = dir.join("repo");
        fs::create_dir_all(root.join("src")).unwrap();
        for args in [
            &["init", "-q"][..],
            &["config", "remote.origin.url", origin],
        ] {
            assert!(
                Command::new("git")
                    .current_dir(&root)
                    .args(args)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        if let Some(backlog) = backlog {
            fs::create_dir(root.join(".fabrica")).unwrap();
            fs::write(
                root.join(".fabrica/config.yml"),
                format!("version: 1\nbacklog: {backlog}\n"),
            )
            .unwrap();
        }
        let mut cmd = fabrica_bin();
        cmd.args(["init", "--json"])
            .current_dir(root.join("src"))
            .env_clear()
            .env("HOME", dir)
            .env("TMPDIR", dir)
            .env(
                "PATH",
                format!("{}:{}", dir.display(), std::env::var("PATH").unwrap()),
            );
        cmd
    }

    const ORIGIN: &str = "https://github.com/ACME/DEMO.git";

    #[test]
    fn init_previews_and_applies_only_the_configured_backlog() {
        for (config, query, target) in [
            ("{issue: 8, label: ignored}", "/issues/8", "#8"),
            ("{label: 'team:queue'}", "labels=team%3Aqueue", "#7"),
            ("{backend: project_v2, project_v2: {number: 3}}", "", ""),
        ] {
            for dry in [true, false] {
                let dir = tempdir().unwrap();
                let path = dir.path();
                let mut cmd = checkout(path, ORIGIN, Some(config));
                if target == "#7" {
                    fs::write(path.join("backlog"), "").unwrap();
                }
                let out = cmd
                    .current_dir(path)
                    .args(["--repo", "acme/demo", "--dir", "repo"])
                    .args(dry.then_some("--dry-run"))
                    .output()
                    .unwrap();
                let report: Value = serde_json::from_slice(&out.stdout).unwrap();
                assert!(out.status.success(), "{report}");
                let items = report["items"].as_array().unwrap();
                let calls = fs::read_to_string(path.join("calls")).unwrap();
                assert!(!calls.contains("POST /repos/acme/demo/issues"));
                assert!(!calls.contains("labels=fabrica") && !calls.contains("labels=ignored"));
                if target.is_empty() {
                    assert!(
                        items
                            .iter()
                            .any(|i| i["category"] == "backlog" && i["status"] == "skipped")
                    );
                    assert!(!calls.contains("/issues") && !calls.contains("isPinned"));
                } else {
                    assert!(calls.contains(query), "{calls}");
                    assert!(items.iter().any(|i| i["category"] == "backlog_issue"
                        && i["target"] == target
                        && i["status"] == "already_exists"));
                    if target == "#7" {
                        let status = if dry { "would_update" } else { "updated" };
                        assert!(items.iter().any(|i| i["category"] == "backlog_pin"
                            && i["target"] == target
                            && i["status"] == status));
                    }
                }
                assert_eq!(calls.contains("issue pin "), !dry && target == "#7");
            }
        }
    }

    #[test]
    fn init_reports_the_failed_lookup_without_creating_or_pinning_a_replacement() {
        for (config, target, reason) in [
            ("{issue: 9, label: ignored}", "#9", "no open issue"),
            ("{issue: 404}", "#404", "failed to query"),
            ("{label: missing}", "missing", "no open issue"),
            ("{label: ambiguous}", "ambiguous", "#7, #8"),
            ("{label: unreadable}", "unreadable", "failed to query"),
        ] {
            let dir = tempdir().unwrap();
            let out = checkout(dir.path(), ORIGIN, Some(config))
                .env("TEST_FRESH", "1")
                .output()
                .unwrap();
            let report: Value = serde_json::from_slice(&out.stdout).unwrap();
            assert!(!out.status.success(), "{report}");
            let item = report["items"]
                .as_array()
                .unwrap()
                .iter()
                .find(|i| i["category"] == "backlog_issue")
                .unwrap();
            assert_eq!(item["status"], "failed");
            assert_eq!(item["target"], target);
            let message = item["message"].as_str().unwrap();
            assert!(
                message.contains(target) && message.contains(reason),
                "{message}"
            );
            let calls = fs::read_to_string(dir.path().join("calls")).unwrap();
            assert!(!calls.contains("POST /repos/acme/demo/issues"));
            assert!(!calls.contains("isPinned") && !calls.contains("issue pin "));
        }
    }

    #[test]
    fn init_rejects_invalid_matching_config_before_writes() {
        let dir = tempdir().unwrap();
        let out = checkout(dir.path(), ORIGIN, Some("{issue: 0}"))
            .env("FABRICA_REPO", " acme/demo ")
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("backlog.issue"));
        assert!(!dir.path().join("calls").exists());
        assert!(!dir.path().join("repo/.github").exists());
    }

    #[test]
    fn init_creates_and_pins_the_default_on_fresh_or_unrelated_checkouts() {
        for (origin, config) in [
            (ORIGIN, None),
            ("https://github.com/other/repo.git", Some("{issue: 0}")),
        ] {
            let dir = tempdir().unwrap();
            let out = checkout(dir.path(), origin, config)
                .args(["--repo", "acme/demo"])
                .env("TEST_FRESH", "1")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            let calls = fs::read_to_string(dir.path().join("calls")).unwrap();
            assert!(calls.contains("labels=fabrica%3Abacklog"));
            assert_eq!(calls.matches("POST /repos/acme/demo/issues ").count(), 1);
            assert_eq!(calls.matches("issue pin 7 --repo acme/demo").count(), 1);
        }
    }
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
fn doctor_validates_issue_types_independently_of_native_dependencies() {
    let dir = tempdir().unwrap();
    let bin = dir.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let calls = dir.path().join("calls");
    install_fake_cli_tools(&bin, true, &calls);
    let config = dir.path().join("types.yml");
    for (enabled, personal, name, status) in [
        (false, false, "Missing", None),
        (true, false, "Defect", Some("pass")),
        (true, false, "Missing", Some("warn")),
        (true, true, "Defect", Some("warn")),
    ] {
        std::fs::write(&calls, "").unwrap();
        std::fs::write(&config, format!(
            "version: 1\nrepo: acme/demo\nbacklog:\n  dependency_source: table\n  issue_types:\n    enabled: {enabled}\n    followup_map:\n      bug: {name}\n"
        )).unwrap();
        let out = fabrica_bin()
            .args(["doctor", "--json", "--config"])
            .arg(&config)
            .env(
                "PATH",
                format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
            )
            .env("GH_TOKEN", "ghp_synthetic_agent_token_11111")
            .env("COPILOT_GITHUB_TOKEN", "github_pat_synthetic_copilot_22222")
            .env("TEST_PERSONAL_REPO", if personal { "1" } else { "" })
            .env_remove("FABRICA_REPO")
            .env_remove("COPILOT_HOME")
            .env_remove("FABRICA_AGENT_APP_ID")
            .env_remove("FABRICA_AGENT_APP_KEY_FILE")
            .env_remove("FABRICA_GITHUB_READ_APP_ID")
            .env_remove("FABRICA_GITHUB_READ_APP_KEY_FILE")
            .env_remove("FABRICA_GITHUB_READ_TOKEN")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stdout)
        );
        let report: Value = serde_json::from_slice(&out.stdout).unwrap();
        let check = report["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == "backlog_issue_types");
        assert_eq!(check.and_then(|c| c["status"].as_str()), status);
        let log = std::fs::read_to_string(&calls).unwrap();
        assert_eq!(
            log.matches("GET /orgs/acme/issue-types").count(),
            usize::from(enabled && !personal)
        );
        let events: Vec<Value> = String::from_utf8_lossy(&out.stderr)
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|v| v["event"] == "backlog.capability_unavailable")
            .collect();
        assert_eq!(events.len(), usize::from(status == Some("warn")));
        if let Some(event) = events.first() {
            assert_eq!(event["capability"], "issue_types");
            assert_eq!(event["fallback"], "labels");
            assert_eq!(
                event["repo_owner_type"],
                if personal { "User" } else { "Organization" }
            );
        }
    }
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
    let run_agent = std::fs::read_to_string(src_run_agent).unwrap();
    let dst_run_agent = write_exec_script(&tools_dir, "run-agent", &run_agent);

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
    let runs_log = scratch_dir.path().join("invocations.log");
    let script = format!(
        "#!/usr/bin/env bash\nif [[ \"${{1:-}}\" == \"version\" ]]; then\n  echo \"fabrica 0.1.0 ({short_sha}, test)\"\n  exit 0\nfi\necho \"$*\" >> \"{}\"\necho \"fatal_config_error: duplicate runner instance\" >&2\nexit 78\n",
        runs_log.display()
    );
    write_exec_script(&bin_cache_dir, &format!("fabrica-{short_sha}"), &script);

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
