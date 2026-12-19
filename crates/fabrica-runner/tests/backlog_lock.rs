#![cfg(unix)]

use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Output};
use tempfile::TempDir;

const SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const OTHER: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

struct Fixture(TempDir);

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let gh = dir.path().join("gh");
        fs::write(
            &gh,
            r#"#!/bin/bash
set -eu
if [[ "$1" == auth ]]; then
  [[ "$*" == "auth token --hostname github.com --user tester" || "$*" == "auth token --hostname github.com" ]]
  [[ -z ${GH_TOKEN:-}${GITHUB_TOKEN:-}${GH_ENTERPRISE_TOKEN:-}${GITHUB_ENTERPRISE_TOKEN:-} ]]
  echo selected-credential
  exit "${AUTH_FAILURE:-0}"
fi
[[ "$GH_TOKEN" == selected-credential && -z ${GITHUB_TOKEN:-}${GH_ENTERPRISE_TOKEN:-} ]]
respond() {
  printf 'HTTP/2.0 %s response\r\n' "$1"
  if [[ ! -e no-date ]]; then printf 'Date: Fri, 18 Dec 2026 %s GMT\r\n' "${CLOCK:-00:00:05}"; fi
  printf '\r\n%s\n' "$2"
  exit "$(($1 >= 400))"
}
case "$4 $5" in
  "GET /user") respond 200 '{"login":"tester"}' ;;
  "GET /repos/example/demo") respond 200 '{"default_branch":"trunk"}' ;;
  "GET /repos/example/demo/commits/trunk") respond 200 '{"commit":{"tree":{"sha":"tree"}}}' ;;
  "POST /repos/example/demo/git/commits")
    cat "$9" > candidate
    respond 201 "{\"sha\":\"$SHA\",\"committer\":{\"date\":\"2026-12-18T00:00:00Z\"},\"message\":\"ok\"}" ;;
  "POST /repos/example/demo/git/refs")
    if [[ -f ref ]]; then respond 422 '{}'; fi
    cp candidate commit
    echo "$SHA" > ref
    respond 201 '{}' ;;
  "GET /repos/example/demo/git/ref/fabrica/locks/backlog")
    if [[ ! -f ref ]]; then respond 404 '{}'; fi
    respond 200 "{\"object\":{\"sha\":\"$(cat ref)\"}}" ;;
  "GET /repos/example/demo/git/commits/"*)
    payload=$(cat commit)
    respond 200 "{\"sha\":\"$(cat ref)\",\"committer\":{\"date\":\"2026-12-18T00:00:00Z\"},${payload#\{}" ;;
  "DELETE /repos/example/demo/git/refs/fabrica/locks/backlog")
    rm ref
    if [[ -f delete-race ]]; then respond 422 '{"message":"Reference does not exist"}'; fi
    respond 204 '' ;;
  *) exit 2 ;;
esac
"#,
        )
        .unwrap();
        fs::set_permissions(gh, fs::Permissions::from_mode(0o755)).unwrap();
        Self(dir)
    }

    fn checkout_command(&self, action: &str) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_fabrica"));
        cmd.current_dir(self.0.path())
            .env("PATH", format!("{}:/bin:/usr/bin", self.0.path().display()))
            .env("GH_TOKEN", "ambient-credential")
            .env("GITHUB_TOKEN", "ambient-credential")
            .env("GH_ENTERPRISE_TOKEN", "ambient-credential")
            .env("FABRICA_BACKLOG_GH_USER", "tester")
            .env("SHA", SHA)
            .args(["backlog", "lock", action, "--json"]);
        cmd
    }

    fn command(&self, action: &str) -> Command {
        let mut cmd = self.checkout_command(action);
        cmd.args(["-R", "example/demo", "--state-file", "state"]);
        cmd
    }

    fn run(&self, action: &str, args: &[&str]) -> Value {
        let result = self.command(action).args(args).output().unwrap();
        assert!(result.status.success(), "{result:?}");
        serde_json::from_slice(&result.stdout).unwrap()
    }
}

#[test]
fn explicit_release_cleans_matching_default_state_in_shared_git_directory() {
    let f = Fixture::new();
    let git = f.0.path().join("git");
    fs::write(
        &git,
        r#"#!/bin/sh
    case "$1" in
        remote) echo 'git@github.com:example/demo.git' ;;
        rev-parse) echo "$PWD/common" ;;
        *) exit 1 ;;
    esac
    "#,
    )
    .unwrap();
    fs::set_permissions(git, fs::Permissions::from_mode(0o755)).unwrap();
    let state = f.0.path().join("common/fabrica-backlog-lock.json");
    let result = f.checkout_command("acquire").output().unwrap();
    assert!(result.status.success(), "{result:?}");
    assert_eq!(
        fs::metadata(&state).unwrap().permissions().mode() & 0o077,
        0
    );
    let result = f
        .checkout_command("release")
        .args(["--sha", SHA])
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    assert!(!state.exists());
}

fn failure(output: &Output, code: i32) {
    assert_eq!(output.status.code(), Some(code), "{output:?}");
    for stream in [&output.stdout, &output.stderr] {
        assert!(!String::from_utf8_lossy(stream).contains("-credential"));
    }
}

#[test]
fn purposes_in_help_preview_and_orphan_commit_include_default_and_aliases() {
    let f = Fixture::new();
    let help = f.command("--help").output().unwrap();
    let invalid = f
        .command("acquire")
        .args(["--purpose", "unknown"])
        .output()
        .unwrap();
    failure(&invalid, 2);
    for purpose in [
        "claim",
        "outcome",
        "release",
        "complete",
        "decompose",
        "groom",
        "",
    ] {
        let mut args = vec!["--issue", "42"];
        if !purpose.is_empty() {
            args.extend(["--purpose", purpose]);
        }
        let expected = if purpose.is_empty() {
            "complete"
        } else {
            purpose
        };
        assert!(String::from_utf8_lossy(&help.stdout).contains(expected));
        assert!(String::from_utf8_lossy(&invalid.stderr).contains(expected));
        args.push("--dry-run");
        let preview = f.run("acquire", &args);
        assert_eq!(preview["purpose"], expected);
        assert_eq!(preview["dry_run"], true);
        assert!(!f.0.path().join("candidate").exists());
        args.pop();
        assert_eq!(f.run("lock", &args)["sha"], SHA);
        let commit: Value =
            serde_json::from_slice(&fs::read(f.0.path().join("commit")).unwrap()).unwrap();
        assert_eq!(commit["parents"], serde_json::json!([]));
        let metadata = fabrica_core::backlog_lock::LockCommitMetadata::parse_message(
            commit["message"].as_str().unwrap(),
        )
        .unwrap();
        assert_eq!(metadata.purpose.as_str(), expected);
        assert_eq!(metadata.issue_number, Some(42));
        assert_eq!(metadata.holder, "tester");
        assert_eq!(f.run("unlock", &[])["released"], true);
        fs::remove_file(f.0.path().join("candidate")).unwrap();
    }
}

#[test]
fn status_contention_fencing_and_sha_checked_cleanup_use_server_time() {
    let f = Fixture::new();
    assert_eq!(f.run("status", &[])["state"], "unlocked");
    f.run("acquire", &[]);
    assert_eq!(f.run("status", &[])["state"], "locked");
    assert_eq!(f.run("verify", &[])["remaining_seconds"], 55);
    failure(
        &f.command("acquire")
            .args(["--max-attempts", "1"])
            .output()
            .unwrap(),
        1,
    );
    failure(
        &f.command("verify")
            .env("CLOCK", "00:00:51")
            .output()
            .unwrap(),
        1,
    );
    fs::write(f.0.path().join("no-date"), "").unwrap();
    failure(&f.command("verify").output().unwrap(), 1);
    fs::remove_file(f.0.path().join("no-date")).unwrap();
    f.run("release", &["--dry-run"]);
    assert!(f.0.path().join("ref").exists());
    assert!(f.0.path().join("state").exists());
    fs::write(f.0.path().join("ref"), OTHER).unwrap();
    for action in ["verify", "release"] {
        failure(&f.command(action).output().unwrap(), 1);
        assert_eq!(fs::read_to_string(f.0.path().join("ref")).unwrap(), OTHER);
    }
    fs::write(f.0.path().join("ref"), SHA).unwrap();
    fs::remove_file(f.0.path().join("state")).unwrap();
    f.run("verify", &["--sha", SHA]);
    f.run("release", &["--sha", SHA]);
    assert_eq!(f.run("status", &[])["state"], "unlocked");
}

#[test]
fn stale_takeover_waits_until_after_grace_and_uses_a_fresh_commit() {
    let f = Fixture::new();
    f.run("acquire", &[]);
    let acquire = |clock| {
        f.command("acquire")
            .env_remove("FABRICA_BACKLOG_GH_USER")
            .env("CLOCK", clock)
            .env("SHA", OTHER)
            .args(["--use-keyring", "--max-attempts", "1"])
            .output()
            .unwrap()
    };
    failure(&acquire("00:01:05"), 1);
    assert_eq!(
        fs::read_to_string(f.0.path().join("ref")).unwrap().trim(),
        SHA
    );
    let result = acquire("00:01:06");
    assert!(result.status.success(), "{result:?}");
    assert_eq!(
        fs::read_to_string(f.0.path().join("ref")).unwrap().trim(),
        OTHER
    );
}

#[test]
fn missing_ref_on_delete_does_not_abort_stale_takeover_or_release() {
    let f = Fixture::new();
    f.run("acquire", &[]);
    fs::write(f.0.path().join("delete-race"), "").unwrap();
    let takeover = f
        .command("acquire")
        .env("CLOCK", "00:01:06")
        .env("SHA", OTHER)
        .args(["--max-attempts", "1"])
        .output()
        .unwrap();
    assert!(takeover.status.success(), "{takeover:?}");
    assert_eq!(
        fs::read_to_string(f.0.path().join("ref")).unwrap().trim(),
        OTHER
    );
    assert_eq!(f.run("release", &[])["released"], true);
    assert!(!f.0.path().join("ref").exists());
    assert!(!f.0.path().join("state").exists());
}

#[test]
fn exec_releases_on_spawn_error_but_never_deletes_a_replacement() {
    let f = Fixture::new();
    failure(
        &f.command("exec")
            .args(["--", "no-such-child"])
            .output()
            .unwrap(),
        1,
    );
    assert!(!f.0.path().join("ref").exists());
    let result = f
        .command("exec")
        .args(["--", "sh", "-c", &format!("echo {OTHER} > ref")])
        .output()
        .unwrap();
    failure(&result, 1);
    assert_eq!(
        fs::read_to_string(f.0.path().join("ref")).unwrap().trim(),
        OTHER
    );
}

#[test]
fn exec_fences_before_spawn_protects_auth_and_cleans_up_even_on_interrupt() {
    let f = Fixture::new();
    let root = f.0.path();
    failure(
        &f.command("acquire")
            .env("AUTH_FAILURE", "1")
            .output()
            .unwrap(),
        1,
    );
    assert!(!root.join("candidate").exists());
    f.run("exec", &["--dry-run", "--", "touch", "ran"]);
    failure(
        &f.command("exec")
            .env("CLOCK", "00:00:51")
            .args(["--", "touch", "ran"])
            .output()
            .unwrap(),
        1,
    );
    assert!(!root.join("ran").exists());
    for (script, code) in [
        (
            r#"test "$GH_TOKEN" = selected-credential && test -z "$GITHUB_TOKEN" &&
            test "$FABRICA_BACKLOG_LOCK_SHA" = "$SHA" && test -n "$FABRICA_BACKLOG_LOCK_ID" &&
            test "$FABRICA_BACKLOG_REPO" = example/demo && test -f "$FABRICA_BACKLOG_STATE_FILE" || exit 2
            echo "$GH_TOKEN"; echo "$GH_TOKEN" >&2; exit 37"#,
            37,
        ),
        ("kill -TERM \"$PPID\"; exec sleep 5", 143),
    ] {
        let result = f
            .command("with-lock")
            .args(["--gh-user", "tester", "--", "sh", "-c", script])
            .output()
            .unwrap();
        failure(&result, code);
        assert!(!root.join("ref").exists());
        assert!(!root.join("state").exists());
    }
    f.run("exec", &["--", "true"]);
    assert!(!root.join("ref").exists());
}
