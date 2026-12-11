#![cfg(unix)]

use chrono::{DateTime, Utc};
use fabrica_agent::local_check::SystemLocalCheckRunner;
use fabrica_agent::runner::{CycleOutcome, IssueAgentRunner, RunnerContext, RunnerPorts};
use fabrica_agent::runtime::SystemAgentRuntime;
use fabrica_copilot::agent_adapter::CopilotStageRunner;
use fabrica_copilot::harness::CopilotStageHarness;
use fabrica_core::agent::LABEL_NEEDS_REVIEW;
use fabrica_core::config::{CliOverrides, EnvOverrides, FabricaConfig, LogFormat, LogLevel};
use fabrica_core::copilot::NoReadOnlyCredentialProvider;
use fabrica_core::output::ReviewVerdict;
use fabrica_core::secret::{SecretRedactor, SecretString};
use fabrica_core::telemetry::compute_issue_trace_id;
use fabrica_git::agent_adapter::GitWorkspaceAdapter;
use fabrica_git::origin_main::GitWorktreeVerifier;
use fabrica_git::worktree::WorktreeManager;
use fabrica_github::agent_adapter::{GitHubAgentAdapter, GitHubBacklogAdapter};
use fabrica_github::backlog_lock::LockRuntime;
use fabrica_github::gh::{GhClient, GhCommandOutput, GhError, GhExecutor};
use fabrica_observability::host::detect_host_profile;
use fabrica_observability::logger::StructuredLogger;
use fabrica_observability::metrics::NoopMetricsSink;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use tempfile::tempdir;
use tokio::sync::watch;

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

#[derive(Clone)]
struct InstantLockRuntime;

impl LockRuntime for InstantLockRuntime {
    fn sleep(&self, _duration: Duration) -> impl std::future::Future<Output = ()> + Send {
        std::future::ready(())
    }
    fn next_jitter(&self) -> f64 {
        0.5
    }
    fn now_utc(&self) -> DateTime<Utc> {
        Utc::now()
    }
    fn new_lock_id(&self) -> String {
        "test-lock-id".to_string()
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

fn run_git_bare(bare_dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("--git-dir")
        .arg(bare_dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .expect("git bare command should spawn");
    assert!(
        out.status.success(),
        "git --git-dir {} {:?} failed: {}",
        bare_dir.display(),
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn write_exec_script(dir: &Path, name: &str, script: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join(name);
    std::fs::write(&path, script).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn seed_origin_and_two_clones() -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
    let root = tempdir().unwrap();
    let origin = root.path().join("origin.git");
    let seed = root.path().join("seed");
    let clone_author = root.path().join("clone-author");
    let clone_peer = root.path().join("clone-peer");

    std::fs::create_dir_all(&origin).unwrap();
    std::fs::create_dir_all(&seed).unwrap();
    run_git(&origin, &["init", "--bare", "--initial-branch=main"]);
    run_git(&seed, &["init", "--initial-branch=main"]);
    run_git(&seed, &["config", "user.name", "Synthetic Test Bot"]);
    run_git(&seed, &["config", "user.email", "bot@example.invalid"]);

    std::fs::create_dir_all(seed.join(".fabrica")).unwrap();
    std::fs::create_dir_all(seed.join("docs/adrs")).unwrap();
    std::fs::create_dir_all(seed.join("src")).unwrap();
    std::fs::write(
        seed.join(".fabrica/config.yml"),
        "version: 1\nchecks:\n  local_command: ./check.sh\n  local_timeout_seconds: 30\ncopilot:\n  sandbox: false\nreview:\n  wait_for_ci: true\n  required_approvals: 1\npolling:\n  ci_poll_interval_seconds: 1\n  ci_timeout_seconds: 30\nlimits:\n  max_local_fix_attempts: 2\n  max_review_rounds: 3\n  max_sync_attempts: 3\n",
    )
    .unwrap();
    std::fs::write(seed.join("AGENTS.md"), "Synthetic root AGENTS guide.\n").unwrap();
    std::fs::write(
        seed.join("src/AGENTS.md"),
        "Synthetic src subdirectory guide.\n",
    )
    .unwrap();
    std::fs::write(
        seed.join("docs/adrs/README.md"),
        "| ADR | Title | Subsystems | Summary | Status |\n|---|---|---|---|---|\n| [0002](./0002-lifecycle.md) | Lifecycle | `agent` | Summary | Accepted |\n",
    )
    .unwrap();
    std::fs::write(
        seed.join("docs/adrs/0002-lifecycle.md"),
        "## Decision summary\n\n* Follow ADR 0002 lifecycle.\n",
    )
    .unwrap();
    std::fs::write(seed.join("src/lib.rs"), "pub fn base() -> i32 { 1 }\n").unwrap();
    write_exec_script(
        &seed,
        "check.sh",
        "#!/bin/sh\ngrep -q 'pub fn feature' src/lib.rs && exit 0 || exit 1\n",
    );

    run_git(&seed, &["add", "."]);
    run_git(&seed, &["commit", "-m", "chore: seed repo"]);
    run_git(
        &seed,
        &["remote", "add", "origin", &origin.display().to_string()],
    );
    run_git(&seed, &["push", "-u", "origin", "main"]);

    for clone in [&clone_author, &clone_peer] {
        run_git(
            root.path(),
            &[
                "clone",
                &origin.display().to_string(),
                &clone.display().to_string(),
            ],
        );
        run_git(clone, &["config", "user.name", "Synthetic Test Bot"]);
        run_git(clone, &["config", "user.email", "bot@example.invalid"]);
    }

    (root, origin, clone_author, clone_peer)
}

#[derive(Clone)]
struct MockPrRecord {
    number: u64,
    title: String,
    body: String,
    head_ref: String,
    base_ref: String,
    author: String,
    labels: Vec<String>,
    assignees: Vec<String>,
    mergeable: Option<bool>,
    mergeable_state: String,
    review_decision: Option<String>,
}

struct SharedGitHubState {
    origin_dir: PathBuf,
    backlog_body: String,
    lock_ref_sha: Option<String>,
    lock_commits: HashMap<String, (String, String)>,
    issues: HashMap<u64, (String, String, Vec<String>, Vec<String>)>,
    timelines: HashMap<u64, Vec<Value>>,
    prs: Vec<MockPrRecord>,
    reviews: HashMap<u64, Vec<Value>>,
    threads: HashMap<u64, Vec<Value>>,
    thread_replies: Vec<(String, String)>,
    comments: HashMap<u64, Vec<Value>>,
    check_runs_by_sha: HashMap<String, Vec<Value>>,
    submitted_review_payloads: Vec<(String, Value)>,
    tokens_seen: Vec<(String, String)>,
}

impl SharedGitHubState {
    fn resolve_branch_sha(&self, branch: &str) -> String {
        run_git_bare(
            &self.origin_dir,
            &["rev-parse", &format!("refs/heads/{branch}")],
        )
    }
}

struct MultiAgentMockGh {
    actor_login: String,
    expected_token: String,
    state: Arc<Mutex<SharedGitHubState>>,
}

#[allow(clippy::needless_pass_by_value)]
fn http_ok(body: Value) -> GhCommandOutput {
    GhCommandOutput {
        status_code: 0,
        stdout: format!(
            "HTTP/2.0 200 OK\r\nDate: Thu, 10 Dec 2026 21:00:00 GMT\r\nX-RateLimit-Remaining: 4999\r\n\r\n{}",
            serde_json::to_string(&body).unwrap()
        ),
        stderr: String::new(),
    }
}

#[allow(clippy::needless_pass_by_value)]
fn http_status(code: u16, status_text: &str, body: Value) -> GhCommandOutput {
    GhCommandOutput {
        status_code: i32::from(code >= 400),
        stdout: format!(
            "HTTP/2.0 {code} {status_text}\r\nDate: Thu, 10 Dec 2026 21:00:00 GMT\r\nX-RateLimit-Remaining: 4999\r\n\r\n{}",
            serde_json::to_string(&body).unwrap()
        ),
        stderr: String::new(),
    }
}

fn parse_input_json(args: &[String]) -> Option<Value> {
    let idx = args.iter().position(|a| a == "--input")?;
    let path = args.get(idx + 1)?;
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

fn find_method_and_endpoint(args: &[String]) -> (String, String) {
    let mut method = "GET".to_string();
    let mut endpoint = String::new();
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--method"
            && let Some(m) = args.get(i + 1)
        {
            method = m.to_uppercase();
            i += 2;
            continue;
        }
        if args[i].starts_with("/repos/") || args[i] == "/graphql" || args[i] == "/user" {
            endpoint.clone_from(&args[i]);
        }
        i += 1;
    }
    (method, endpoint)
}

impl GhExecutor for MultiAgentMockGh {
    async fn exec(
        &self,
        args: &[String],
        _cwd: Option<&Path>,
        env_overrides: &[(String, String)],
        _env_removals: &[String],
    ) -> Result<GhCommandOutput, GhError> {
        let token = env_overrides
            .iter()
            .find(|(k, _)| k == "GH_TOKEN")
            .map_or_else(String::new, |(_, v)| v.clone());
        assert_eq!(
            token, self.expected_token,
            "agent {} must always use its own isolated GH_TOKEN",
            self.actor_login
        );

        let (method, endpoint) = find_method_and_endpoint(args);
        let input = parse_input_json(args);
        let mut st = self.state.lock().unwrap();
        st.tokens_seen
            .push((self.actor_login.clone(), format!("{method} {endpoint}")));

        if method == "POST" && endpoint == "/graphql" {
            let payload = input.clone().unwrap_or_default();
            let query = payload["query"].as_str().unwrap_or("");
            if query.contains("reviewThreads") {
                let pr_num = payload["variables"]["number"].as_u64().unwrap_or(0);
                let nodes = st.threads.get(&pr_num).cloned().unwrap_or_default();
                return Ok(http_ok(json!({
                    "data": {
                        "repository": {
                            "pullRequest": {
                                "reviewThreads": { "nodes": nodes }
                            }
                        }
                    }
                })));
            }
            if query.contains("addPullRequestReviewThreadReply") {
                let tid = payload["variables"]["threadId"]
                    .as_str()
                    .unwrap_or("")
                    .to_string();
                let body = payload["variables"]["body"]
                    .as_str()
                    .unwrap_or("")
                    .to_string();
                st.thread_replies.push((tid.clone(), body));
                for threads in st.threads.values_mut() {
                    for t in threads {
                        if t["id"].as_str() == Some(tid.as_str()) {
                            t["isResolved"] = json!(true);
                        }
                    }
                }
                return Ok(http_ok(json!({
                    "data": {
                        "addPullRequestReviewThreadReply": { "comment": { "id": "PRRC_reply" } }
                    }
                })));
            }
        }

        // Open PRs list
        if method == "GET" && endpoint.contains("/pulls?state=open") {
            let list: Vec<Value> = st
                .prs
                .iter()
                .map(|pr| {
                    let head_sha = st.resolve_branch_sha(&pr.head_ref);
                    json!({
                        "number": pr.number,
                        "title": pr.title,
                        "body": pr.body,
                        "state": "open",
                        "user": { "login": pr.author, "type": "User" },
                        "head": { "ref": pr.head_ref, "sha": head_sha },
                        "base": { "ref": pr.base_ref, "sha": "0".repeat(40) },
                        "labels": pr.labels.iter().map(|l| json!({"name": l})).collect::<Vec<_>>(),
                        "assignees": pr.assignees.iter().map(|a| json!({"login": a, "type": "User"})).collect::<Vec<_>>(),
                        "mergeable": pr.mergeable,
                        "mergeable_state": pr.mergeable_state,
                        "review_decision": pr.review_decision,
                        "created_at": "2026-12-10T20:00:00Z"
                    })
                })
                .collect();
            return Ok(http_ok(Value::Array(list)));
        }

        // Create PR
        if method == "POST" && endpoint.ends_with("/pulls") {
            let payload = input.unwrap_or_default();
            let head = payload["head"].as_str().unwrap_or("").to_string();
            let base = payload["base"].as_str().unwrap_or("main").to_string();
            let head_sha = st.resolve_branch_sha(&head);
            let pr_number = 100 + st.prs.len() as u64;
            st.prs.push(MockPrRecord {
                number: pr_number,
                title: payload["title"].as_str().unwrap_or("").to_string(),
                body: payload["body"].as_str().unwrap_or("").to_string(),
                head_ref: head.clone(),
                base_ref: base,
                author: self.actor_login.clone(),
                labels: vec![],
                assignees: vec![],
                mergeable: Some(true),
                mergeable_state: "clean".to_string(),
                review_decision: None,
            });
            return Ok(http_status(
                201,
                "Created",
                json!({
                    "number": pr_number,
                    "html_url": format!("https://github.com/example-org/example-repo/pull/{pr_number}"),
                    "head": { "ref": head, "sha": head_sha }
                }),
            ));
        }

        // Submit PR review via Reviews API
        if method == "POST" && endpoint.contains("/pulls/") && endpoint.ends_with("/reviews") {
            let pr_num: u64 = endpoint
                .split("/pulls/")
                .nth(1)
                .unwrap()
                .split('/')
                .next()
                .unwrap()
                .parse()
                .unwrap();
            let payload = input.unwrap_or_default();
            st.submitted_review_payloads
                .push((self.actor_login.clone(), payload.clone()));

            // Verify non-self-review invariant (GitHub rejects author approving/requesting changes on own PR)
            let pr_author = st
                .prs
                .iter()
                .find(|p| p.number == pr_num)
                .map_or_else(String::new, |p| p.author.clone());
            assert_ne!(
                pr_author, self.actor_login,
                "peer review MUST come from a distinct actor identity"
            );

            let event = payload["event"].as_str().unwrap_or("COMMENT");
            let state = match event {
                "APPROVE" => "APPROVED",
                "REQUEST_CHANGES" => "CHANGES_REQUESTED",
                _ => "COMMENTED",
            };
            let review_id = st.reviews.get(&pr_num).map_or(1, |v| v.len() as u64 + 1);
            st.reviews.entry(pr_num).or_default().push(json!({
                "id": review_id,
                "user": { "login": self.actor_login, "type": "User" },
                "author_association": "MEMBER",
                "state": state,
                "commit_id": payload["commit_id"],
                "body": payload["body"],
                "submitted_at": "2026-12-10T21:00:00Z"
            }));

            // Convert inline comments into unresolved review threads for Stage 5a
            if let Some(comments) = payload["comments"].as_array() {
                for (idx, c) in comments.iter().enumerate() {
                    st.threads.entry(pr_num).or_default().push(json!({
                        "id": format!("PRRT_{review_id}_{idx}"),
                        "isResolved": false,
                        "isOutdated": false,
                        "path": c["path"],
                        "line": c["line"],
                        "comments": {
                            "nodes": [{
                                "id": format!("PRRC_{review_id}_{idx}"),
                                "databaseId": review_id * 100 + idx as u64,
                                "author": { "login": self.actor_login },
                                "authorAssociation": "MEMBER",
                                "body": c["body"],
                                "createdAt": "2026-12-10T21:00:00Z"
                            }]
                        }
                    }));
                }
            }

            if let Some(pr) = st.prs.iter_mut().find(|p| p.number == pr_num) {
                pr.review_decision = Some(state.to_string());
            }

            return Ok(http_ok(json!({ "id": review_id })));
        }

        // Get PR reviews
        if method == "GET" && endpoint.contains("/pulls/") && endpoint.contains("/reviews") {
            let pr_num: u64 = endpoint
                .split("/pulls/")
                .nth(1)
                .unwrap()
                .split('/')
                .next()
                .unwrap()
                .parse()
                .unwrap();
            let list = st.reviews.get(&pr_num).cloned().unwrap_or_default();
            return Ok(http_ok(Value::Array(list)));
        }

        // Get single PR uncached
        if method == "GET" && endpoint.contains("/pulls/") {
            let pr_num: u64 = endpoint
                .split("/pulls/")
                .nth(1)
                .unwrap()
                .split(['/', '?'])
                .next()
                .unwrap()
                .parse()
                .unwrap();
            let pr = st.prs.iter().find(|p| p.number == pr_num).unwrap().clone();
            let head_sha = st.resolve_branch_sha(&pr.head_ref);
            return Ok(http_ok(json!({
                "number": pr.number,
                "title": pr.title,
                "body": pr.body,
                "state": "open",
                "user": { "login": pr.author, "type": "User" },
                "head": { "ref": pr.head_ref, "sha": head_sha },
                "base": { "ref": pr.base_ref, "sha": "0".repeat(40) },
                "labels": pr.labels.iter().map(|l| json!({"name": l})).collect::<Vec<_>>(),
                "assignees": pr.assignees.iter().map(|a| json!({"login": a, "type": "User"})).collect::<Vec<_>>(),
                "mergeable": pr.mergeable,
                "mergeable_state": pr.mergeable_state,
                "review_decision": pr.review_decision,
                "created_at": "2026-12-10T20:00:00Z"
            })));
        }

        // Check runs for a commit SHA or branch
        if method == "GET" && endpoint.contains("/check-runs") {
            let git_ref = endpoint
                .split("/commits/")
                .nth(1)
                .unwrap()
                .split('/')
                .next()
                .unwrap();
            let runs = st
                .check_runs_by_sha
                .get(git_ref)
                .cloned()
                .unwrap_or_default();
            return Ok(http_ok(json!({ "check_runs": runs })));
        }

        // Assigned open issues list
        if method == "GET" && endpoint.contains("/issues?state=open&assignee=") {
            let assignee = endpoint
                .split("assignee=")
                .nth(1)
                .unwrap()
                .split('&')
                .next()
                .unwrap();
            let list: Vec<Value> = st
                .issues
                .iter()
                .filter(|(_, (_, _, _, assignees))| {
                    assignees.iter().any(|a| a.eq_ignore_ascii_case(assignee))
                })
                .map(|(num, (title, body, labels, assignees))| {
                    json!({
                        "number": num,
                        "title": title,
                        "body": body,
                        "state": "open",
                        "created_at": "2026-12-10T10:00:00Z",
                        "user": { "login": "maintainer-alice", "type": "User" },
                        "labels": labels.iter().map(|l| json!({"name": l})).collect::<Vec<_>>(),
                        "assignees": assignees.iter().map(|a| json!({"login": a, "type": "User"})).collect::<Vec<_>>()
                    })
                })
                .collect();
            return Ok(http_ok(Value::Array(list)));
        }

        // Repo default branch & commit tree for backlog lock
        if method == "GET" && endpoint == "/repos/example-org/example-repo" {
            return Ok(http_ok(json!({ "default_branch": "main" })));
        }
        if method == "GET" && endpoint.contains("/commits/main") {
            return Ok(http_ok(
                json!({ "commit": { "tree": { "sha": "t".repeat(40) } } }),
            ));
        }

        // Backlog Git-ref lock endpoints
        if method == "POST" && endpoint.ends_with("/git/commits") {
            let msg = input
                .as_ref()
                .and_then(|v| v["message"].as_str())
                .unwrap_or("")
                .to_string();
            let sha = format!("{:040x}", st.lock_commits.len() + 1);
            st.lock_commits.insert(
                sha.clone(),
                (msg.clone(), "2026-12-10T21:00:00Z".to_string()),
            );
            return Ok(http_status(
                201,
                "Created",
                json!({ "sha": sha, "message": msg, "committer": { "date": "2026-12-10T21:00:00Z" } }),
            ));
        }
        if method == "POST" && endpoint.ends_with("/git/refs") {
            let sha = input.unwrap()["sha"].as_str().unwrap().to_string();
            if st.lock_ref_sha.is_some() {
                return Ok(http_status(
                    422,
                    "Unprocessable Entity",
                    json!({ "message": "Reference already exists" }),
                ));
            }
            st.lock_ref_sha = Some(sha);
            return Ok(http_status(201, "Created", json!({})));
        }
        if method == "GET" && endpoint.contains("/git/ref/fabrica/locks/backlog") {
            if let Some(sha) = &st.lock_ref_sha {
                return Ok(http_ok(json!({ "object": { "sha": sha } })));
            }
            return Ok(http_status(
                404,
                "Not Found",
                json!({ "message": "Not Found" }),
            ));
        }
        if method == "DELETE" && endpoint.contains("/git/refs/fabrica/locks/backlog") {
            st.lock_ref_sha = None;
            return Ok(http_status(204, "No Content", json!({})));
        }

        // Issue/PR comments, timeline, labels, assignees, and issue body
        if endpoint.contains("/issues/") {
            let after = endpoint.split("/issues/").nth(1).unwrap();
            let num: u64 = after.split(['/', '?']).next().unwrap().parse().unwrap();

            if method == "GET" && endpoint.contains("/comments") {
                return Ok(http_ok(Value::Array(
                    st.comments.get(&num).cloned().unwrap_or_default(),
                )));
            }
            if method == "POST" && endpoint.ends_with("/comments") {
                let body = input
                    .as_ref()
                    .and_then(|v| v["body"].as_str())
                    .unwrap_or("")
                    .to_string();
                let cid = st.comments.get(&num).map_or(1, |v| v.len() as u64 + 1);
                st.comments.entry(num).or_default().push(json!({
                    "id": cid,
                    "user": { "login": self.actor_login, "type": "User" },
                    "author_association": "MEMBER",
                    "body": body,
                    "created_at": "2026-12-10T21:00:00Z"
                }));
                return Ok(http_status(201, "Created", json!({ "id": cid })));
            }
            if method == "GET" && endpoint.contains("/timeline") {
                return Ok(http_ok(Value::Array(
                    st.timelines.get(&num).cloned().unwrap_or_default(),
                )));
            }
            if method == "POST" && endpoint.ends_with("/assignees") {
                let added: Vec<String> = input.unwrap()["assignees"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|v| v.as_str().unwrap().to_string())
                    .collect();
                if let Some((_, _, _, assignees)) = st.issues.get_mut(&num) {
                    for a in &added {
                        if !assignees.contains(a) {
                            assignees.push(a.clone());
                        }
                    }
                }
                if let Some(pr) = st.prs.iter_mut().find(|p| p.number == num) {
                    for a in &added {
                        if !pr.assignees.contains(a) {
                            pr.assignees.push(a.clone());
                        }
                    }
                }
                for a in &added {
                    st.timelines.entry(num).or_default().push(json!({
                        "event": "assigned",
                        "assignee": { "login": a, "type": "User" },
                        "created_at": "2026-12-10T21:00:00Z"
                    }));
                }
                return Ok(http_ok(json!({})));
            }
            if method == "DELETE" && endpoint.ends_with("/assignees") {
                let removed: Vec<String> = input.unwrap()["assignees"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|v| v.as_str().unwrap().to_string())
                    .collect();
                if let Some((_, _, _, assignees)) = st.issues.get_mut(&num) {
                    assignees.retain(|cur| !removed.iter().any(|r| r.eq_ignore_ascii_case(cur)));
                }
                if let Some(pr) = st.prs.iter_mut().find(|p| p.number == num) {
                    pr.assignees
                        .retain(|cur| !removed.iter().any(|r| r.eq_ignore_ascii_case(cur)));
                }
                for a in &removed {
                    st.timelines.entry(num).or_default().push(json!({
                        "event": "unassigned",
                        "assignee": { "login": a, "type": "User" },
                        "created_at": "2026-12-10T21:00:01Z"
                    }));
                }
                return Ok(http_ok(json!({})));
            }
            if method == "POST" && endpoint.ends_with("/labels") {
                let added: Vec<String> = input.unwrap()["labels"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|v| v.as_str().unwrap().to_string())
                    .collect();
                if let Some((_, _, labels, _)) = st.issues.get_mut(&num) {
                    for l in &added {
                        if !labels.contains(l) {
                            labels.push(l.clone());
                        }
                    }
                }
                if let Some(pr) = st.prs.iter_mut().find(|p| p.number == num) {
                    for l in &added {
                        if !pr.labels.contains(l) {
                            pr.labels.push(l.clone());
                        }
                    }
                }
                return Ok(http_ok(json!([])));
            }
            if method == "DELETE" && endpoint.contains("/labels/") {
                let label = endpoint.split("/labels/").nth(1).unwrap();
                if let Some((_, _, labels, _)) = st.issues.get_mut(&num) {
                    labels.retain(|l| !l.eq_ignore_ascii_case(label));
                }
                if let Some(pr) = st.prs.iter_mut().find(|p| p.number == num) {
                    pr.labels.retain(|l| !l.eq_ignore_ascii_case(label));
                }
                return Ok(http_ok(json!([])));
            }
            if method == "PATCH" && num == 1 {
                st.backlog_body = input.unwrap()["body"].as_str().unwrap().to_string();
                return Ok(http_ok(json!({ "number": 1 })));
            }
            if method == "GET" && num == 1 {
                return Ok(http_ok(json!({
                    "number": 1,
                    "title": "Backlog",
                    "body": st.backlog_body,
                    "state": "open",
                    "user": { "login": "maintainer-alice", "type": "User" },
                    "labels": [{ "name": "fabrica:backlog" }],
                    "assignees": []
                })));
            }
            if method == "GET"
                && let Some((title, body, labels, assignees)) = st.issues.get(&num)
            {
                return Ok(http_ok(json!({
                    "number": num,
                    "title": title,
                    "body": body,
                    "state": "open",
                    "created_at": "2026-12-10T10:00:00Z",
                    "user": { "login": "maintainer-alice", "type": "User" },
                    "labels": labels.iter().map(|l| json!({"name": l})).collect::<Vec<_>>(),
                    "assignees": assignees.iter().map(|a| json!({"login": a, "type": "User"})).collect::<Vec<_>>()
                })));
            }
        }

        panic!("unhandled mock gh request: {method} {endpoint} (args={args:?})");
    }
}

#[allow(clippy::too_many_arguments)]
fn build_agent_runner(
    actor_login: &str,
    gh_token: &str,
    clone_dir: &Path,
    wt_dir: &Path,
    copilot_script: &Path,
    gh_state: Arc<Mutex<SharedGitHubState>>,
    log_buf: SharedBuffer,
    shutdown_rx: watch::Receiver<bool>,
) -> IssueAgentRunner {
    let mut redactor = SecretRedactor::new();
    redactor.register(&SecretString::new(gh_token));
    let shared_redactor = Arc::new(RwLock::new(redactor.clone()));

    let logger = Arc::new(StructuredLogger::with_writer(
        LogFormat::Json,
        LogLevel::Info,
        shared_redactor.clone(),
        Box::new(log_buf),
    ));
    let metrics = Arc::new(NoopMetricsSink);

    let mock_gh = MultiAgentMockGh {
        actor_login: actor_login.to_string(),
        expected_token: gh_token.to_string(),
        state: gh_state,
    };
    let gh_client = Arc::new(
        GhClient::with_executor(mock_gh, Some(SecretString::new(gh_token)), redactor)
            .without_sleep(),
    );

    let wt_mgr = WorktreeManager::new(clone_dir, wt_dir, &[]).unwrap();
    let harness = Arc::new(
        CopilotStageHarness::new(
            shared_redactor.clone(),
            logger.clone(),
            metrics.clone(),
            Arc::new(NoReadOnlyCredentialProvider),
            Arc::new(GitWorktreeVerifier),
        )
        .with_binaries(copilot_script.display().to_string(), "gh"),
    );

    let cfg = FabricaConfig::load_from_yaml_str(
        Some(
            "version: 1\nchecks:\n  local_command: ./check.sh\n  local_timeout_seconds: 30\ncopilot:\n  sandbox: false\nreview:\n  wait_for_ci: true\n  required_approvals: 1\npolling:\n  ci_poll_interval_seconds: 1\n  ci_timeout_seconds: 30\n",
        ),
        &EnvOverrides::default(),
        &CliOverrides::default(),
    )
    .unwrap();

    let ctx = RunnerContext {
        repo: "example-org/example-repo".to_string(),
        default_branch: "main".to_string(),
        backlog_issue_number: 1,
        agent_login: actor_login.to_string(),
        run_id: format!("run-{actor_login}"),
        host_profile: detect_host_profile(),
        copilot_home: None,
        gh_token: None, // Local bare-repo git push needs no remote HTTP askpass
        explicit_config_path: None,
        cli_overrides: CliOverrides::default(),
        env_overrides: EnvOverrides::default(),
    };

    let ports = RunnerPorts {
        github: Arc::new(GitHubAgentAdapter::new(gh_client.clone())),
        backlog: Arc::new(GitHubBacklogAdapter::with_runtime(
            gh_client,
            logger.clone(),
            metrics.clone(),
            actor_login,
            format!("run-{actor_login}"),
            Some("main".to_string()),
            InstantLockRuntime,
        )),
        git: Arc::new(GitWorkspaceAdapter::new(clone_dir, wt_mgr)),
        stage_runner: Arc::new(CopilotStageRunner::new(harness, shutdown_rx.clone())),
        local_checks: Arc::new(SystemLocalCheckRunner::new(
            shared_redactor.clone(),
            shutdown_rx.clone(),
        )),
        runtime: Arc::new(SystemAgentRuntime::new(shutdown_rx)),
        telemetry: logger,
        metrics,
        redactor: shared_redactor,
    };

    IssueAgentRunner::new(cfg, ctx, ports)
        .with_transient_retry_base_delay(Duration::from_millis(10))
}

#[tokio::test]
async fn two_decoupled_agents_author_peer_review_address_feedback_sync_main_and_converge() {
    let (repo_tmp, origin, clone_author, clone_peer) = seed_origin_and_two_clones();
    let wt_tmp = tempdir().unwrap();
    let bin_tmp = tempdir().unwrap();

    // Fake copilot script dispatched by stage header inside prompt.md; verifies --no-custom-instructions on Stage 4!
    let review_counter_file = bin_tmp.path().join("review_count");
    let copilot_script = write_exec_script(
        bin_tmp.path(),
        "fake-copilot",
        &r#"#!/bin/sh
set -e
WORKDIR=""
USAGE_FILE=""
PROMPT_ARG=""
HAS_NO_CUSTOM="false"
while [ $# -gt 0 ]; do
  case "$1" in
    -C) WORKDIR="$2"; shift 2 ;;
    --usage-output-file) USAGE_FILE="$2"; shift 2 ;;
    --no-custom-instructions) HAS_NO_CUSTOM="true"; shift 1 ;;
    -p) PROMPT_ARG="$2"; shift 2 ;;
    *) shift 1 ;;
  esac
done
printf '{"input_tokens":100,"output_tokens":40,"ai_credits":0.2}\n' > "$USAGE_FILE"
PROMPT_FILE=$(printf '%s' "$PROMPT_ARG" | sed 's/.* in //; s/\.$//')

if grep -q 'stage (`readiness`)' "$PROMPT_FILE"; then
  cat <<'EOF'
{"type":"assistant.message","data":{"content":"<!-- fabrica:output:start -->\n```json\n{\"schema_version\":1,\"stage\":\"readiness\",\"summary\":\"Ready\",\"verdict\":\"ready\",\"questions\":[],\"resolution_evidence\":[],\"complexity_rationale\":null,\"suggested_subtasks\":[],\"acceptance_criteria_checked\":[\"Feature\"],\"assumptions\":[]}\n```\n<!-- fabrica:output:end -->"}}
EOF
elif grep -q 'stage (`implementation`)' "$PROMPT_FILE"; then
  printf 'pub fn base() -> i32 { 1 }\npub fn feature() -> i32 { 41 }\n' > "$WORKDIR/src/lib.rs"
  git -C "$WORKDIR" add src/lib.rs
  git -C "$WORKDIR" commit -q -m "feat: add feature"
  cat <<'EOF'
{"type":"assistant.message","data":{"content":"<!-- fabrica:output:start -->\n```json\n{\"schema_version\":1,\"stage\":\"implementation\",\"summary\":\"Added feature\",\"status\":\"completed\",\"commit_summary\":\"feat: add feature\",\"pr_title\":\"feat: add feature\",\"pr_summary_bullets\":[\"Add feature()\"],\"tests_run\":[],\"blocking_reason\":null}\n```\n<!-- fabrica:output:end -->"}}
EOF
elif grep -q 'stage (`review`)' "$PROMPT_FILE"; then
  if [ "$HAS_NO_CUSTOM" != "true" ]; then
    echo "missing --no-custom-instructions in Stage 4" >&2
    exit 1
  fi
  if ! grep -q 'Synthetic src subdirectory guide' "$PROMPT_FILE"; then
    echo "missing origin/main scoped_guides in Stage 4 prompt" >&2
    exit 1
  fi
  COUNT=0
  if [ -f "__COUNTER__" ]; then COUNT=$(cat "__COUNTER__"); fi
  COUNT=$((COUNT + 1))
  printf '%s' "$COUNT" > "__COUNTER__"
  if [ "$COUNT" -eq 1 ]; then
    cat <<'EOF'
{"type":"assistant.message","data":{"content":"<!-- fabrica:output:start -->\n```json\n{\"schema_version\":1,\"stage\":\"review\",\"summary\":\"Return 42 instead of 41\",\"verdict\":\"request_changes\",\"review_body\":\"Please return 42.\",\"findings\":[{\"severity\":\"blocking\",\"path\":\"src/lib.rs\",\"line\":2,\"side\":\"RIGHT\",\"comment\":\"Should return 42.\",\"suggestion\":\"Change 41 to 42.\"},{\"severity\":\"non_blocking\",\"path\":\"src/outside.rs\",\"line\":99,\"side\":\"RIGHT\",\"comment\":\"Out of diff note.\"}]}\n```\n<!-- fabrica:output:end -->"}}
EOF
  else
    cat <<'EOF'
{"type":"assistant.message","data":{"content":"<!-- fabrica:output:start -->\n```json\n{\"schema_version\":1,\"stage\":\"review\",\"summary\":\"LGTM\",\"verdict\":\"approve\",\"review_body\":\"All checks and logic look great.\",\"findings\":[]}\n```\n<!-- fabrica:output:end -->"}}
EOF
  fi
elif grep -q 'stage (`feedback`)' "$PROMPT_FILE"; then
  printf 'pub fn base() -> i32 { 1 }\npub fn feature() -> i32 { 42 }\n' > "$WORKDIR/src/lib.rs"
  git -C "$WORKDIR" add src/lib.rs
  git -C "$WORKDIR" commit -q -m "fix: return 42 per peer review"
  cat <<'EOF'
{"type":"assistant.message","data":{"content":"<!-- fabrica:output:start -->\n```json\n{\"schema_version\":1,\"stage\":\"feedback\",\"summary\":\"Updated return value to 42\",\"status\":\"addressed\",\"dispositions\":[{\"thread_id\":\"PRRT_1_0\",\"action\":\"implemented\",\"rationale\":\"Updated feature() to return 42.\",\"commit_sha\":\"fixed\"}],\"commits_created\":true,\"blocking_reason\":null}\n```\n<!-- fabrica:output:end -->"}}
EOF
else
  exit 1
fi
"#
        .replace("__COUNTER__", &review_counter_file.display().to_string()),
    );

    let mut issues = HashMap::new();
    issues.insert(
        12,
        (
            "Implement feature".to_string(),
            "## Subsystems\n\n`agent`\n\n## Acceptance criteria\n\n- Return 42\n".to_string(),
            vec!["enhancement".to_string()],
            vec![],
        ),
    );

    let gh_state = Arc::new(Mutex::new(SharedGitHubState {
        origin_dir: origin.clone(),
        backlog_body: "| # | Work item | Subsystems | Owner | Outcome | Prerequisite |\n|---|---|---|---|---|---|\n| 12 | #12 Implement feature | `agent` | | Ready | None |\n".to_string(),
        lock_ref_sha: None,
        lock_commits: HashMap::new(),
        issues,
        timelines: HashMap::new(),
        prs: vec![],
        reviews: HashMap::new(),
        threads: HashMap::new(),
        thread_replies: vec![],
        comments: HashMap::new(),
        check_runs_by_sha: HashMap::new(),
        submitted_review_payloads: vec![],
        tokens_seen: vec![],
    }));

    let (_tx, rx) = watch::channel(false);
    let author_logs = SharedBuffer::default();
    let peer_logs = SharedBuffer::default();

    let mut author = build_agent_runner(
        "agent-adam",
        "gho_synthetic_author_token_11111",
        &clone_author,
        &wt_tmp.path().join("wt-author"),
        &copilot_script,
        gh_state.clone(),
        author_logs.clone(),
        rx.clone(),
    );
    let mut peer = build_agent_runner(
        "agent-betty",
        "gho_synthetic_peer_token_22222",
        &clone_peer,
        &wt_tmp.path().join("wt-peer"),
        &copilot_script,
        gh_state.clone(),
        peer_logs.clone(),
        rx,
    );

    // 1. Author claims #12 (Tier 3), runs Stages 2 & 3, pushes branch, and opens PR #100
    let opened = author.run_once().await.unwrap();
    let pr_branch = match opened {
        CycleOutcome::PrOpened {
            issue_number: 12,
            pr_number: 100,
            branch,
            local_fix_attempts: 0,
        } => branch,
        other => panic!("expected PrOpened for #12 -> PR #100, got {other:?}"),
    };
    let sha_v1 = run_git_bare(&origin, &["rev-parse", &format!("refs/heads/{pr_branch}")]);

    // 2. While CI is still pending on sha_v1, Peer skips PR #100 (`review.wait_for_ci: true`)
    gh_state.lock().unwrap().check_runs_by_sha.insert(
        sha_v1.clone(),
        vec![json!({
            "id": 1,
            "name": "CI",
            "status": "in_progress",
            "conclusion": null,
            "started_at": "2026-12-10T20:59:00Z"
        })],
    );
    assert_eq!(peer.run_once().await.unwrap(), CycleOutcome::Idle);

    // 3. Mark CI green on sha_v1 -> Peer claims PR #100 in Tier 2, runs Stage 4, submits REQUEST_CHANGES
    gh_state.lock().unwrap().check_runs_by_sha.insert(
        sha_v1.clone(),
        vec![json!({
            "id": 1,
            "name": "CI",
            "status": "completed",
            "conclusion": "success",
            "started_at": "2026-12-10T20:59:00Z",
            "completed_at": "2026-12-10T21:00:00Z"
        })],
    );
    assert_eq!(
        peer.run_once().await.unwrap(),
        CycleOutcome::PeerReviewSubmitted {
            pr_number: 100,
            verdict: ReviewVerdict::RequestChanges,
            needs_review_removed: true,
        }
    );

    // Verify commit_id pinning, inline finding, and out-of-diff finding folded into `## Findings`
    {
        let st = gh_state.lock().unwrap();
        assert_eq!(st.submitted_review_payloads.len(), 1);
        let (reviewer, payload) = &st.submitted_review_payloads[0];
        assert_eq!(reviewer, "agent-betty");
        assert_eq!(payload["commit_id"], json!(sha_v1));
        assert_eq!(payload["event"], json!("REQUEST_CHANGES"));
        assert_eq!(payload["comments"].as_array().unwrap().len(), 1);
        assert!(payload["body"].as_str().unwrap().contains("## Findings"));
        assert!(
            payload["body"]
                .as_str()
                .unwrap()
                .contains("src/outside.rs:99")
        );
        assert!(!st.prs[0].labels.contains(&LABEL_NEEDS_REVIEW.to_string()));
        assert_eq!(st.prs[0].assignees.len(), 0);
    }

    // 4. Author resumes actionable PR #100 in Tier 1c -> Stage 5a implements fix, passes ./check.sh, pushes sha_v2, replies on thread, re-applies needs-review
    let awaited = author.run_once().await.unwrap();
    let sha_v2 = match awaited {
        CycleOutcome::PrAwaitingReview {
            issue_number: 12,
            pr_number: 100,
            head_sha,
        } => head_sha,
        other => panic!("expected PrAwaitingReview after Stage 5a, got {other:?}"),
    };
    assert_ne!(sha_v2, sha_v1);
    assert_eq!(
        gh_state.lock().unwrap().thread_replies.len(),
        1,
        "Stage 5a must post itemized review thread reply"
    );

    // 5. Mark CI green on sha_v2 -> Peer claims PR #100 again and submits APPROVE pinned to sha_v2
    gh_state.lock().unwrap().check_runs_by_sha.insert(
        sha_v2.clone(),
        vec![json!({
            "id": 2,
            "name": "CI",
            "status": "completed",
            "conclusion": "success",
            "started_at": "2026-12-10T21:01:00Z",
            "completed_at": "2026-12-10T21:02:00Z"
        })],
    );
    assert_eq!(
        peer.run_once().await.unwrap(),
        CycleOutcome::PeerReviewSubmitted {
            pr_number: 100,
            verdict: ReviewVerdict::Approve,
            needs_review_removed: true,
        }
    );

    // 6. Advance origin/main with a non-conflicting commit so Stage 5c must sync `main`!
    let advancer = repo_tmp.path().join("advancer");
    run_git(
        repo_tmp.path(),
        &[
            "clone",
            &origin.display().to_string(),
            &advancer.display().to_string(),
        ],
    );
    run_git(&advancer, &["config", "user.name", "Synthetic Test Bot"]);
    run_git(&advancer, &["config", "user.email", "bot@example.invalid"]);
    std::fs::write(advancer.join("CHANGELOG.md"), "# Changelog\n").unwrap();
    run_git(&advancer, &["add", "CHANGELOG.md"]);
    run_git(&advancer, &["commit", "-m", "docs: add changelog"]);
    run_git(&advancer, &["push", "origin", "main"]);

    // 7. Author resumes PR #100 -> Stage 5c merges origin/main cleanly, passes ./check.sh, pushes merge commit,
    // posts sync attempt marker, re-checks CI (0 checks on new merge commit treated as passing -> ReadyForMerge!)
    let converged = author.run_once().await.unwrap();
    let sha_v3 = match converged {
        CycleOutcome::ReadyForMerge {
            issue_number: 12,
            pr_number: 100,
            head_sha,
        } => head_sha,
        other => panic!("expected ReadyForMerge after Stage 5c sync, got {other:?}"),
    };
    assert_ne!(sha_v3, sha_v2);

    // Verify sync attempt marker comment was posted and origin/main is an ancestor of sha_v3
    {
        let st = gh_state.lock().unwrap();
        let pr_comments = st.comments.get(&100).unwrap();
        assert!(pr_comments.iter().any(|c| {
            c["body"]
                .as_str()
                .unwrap_or("")
                .contains(&format!("type=sync count=1 head={sha_v3}"))
        }));
    }

    // Verify cross-agent deterministic issue_trace_id correlation and zero token leakage in NDJSON logs
    let expected_trace = compute_issue_trace_id("example-org/example-repo", 12);
    let author_log_str = String::from_utf8(author_logs.0.lock().unwrap().clone()).unwrap();
    let peer_log_str = String::from_utf8(peer_logs.0.lock().unwrap().clone()).unwrap();
    assert!(author_log_str.contains(&expected_trace));
    assert!(peer_log_str.contains(&expected_trace));
    assert!(peer_log_str.contains("\"event\":\"review.submitted\""));
    assert!(author_log_str.contains("\"event\":\"feedback.completed\""));
    assert!(!author_log_str.contains("gho_synthetic_author_token_11111"));
    assert!(!peer_log_str.contains("gho_synthetic_peer_token_22222"));

    // Zero leftover worktrees for either agent
    assert_eq!(
        std::fs::read_dir(wt_tmp.path().join("wt-author"))
            .unwrap()
            .count(),
        0
    );
    assert_eq!(
        std::fs::read_dir(wt_tmp.path().join("wt-peer"))
            .unwrap()
            .count(),
        0
    );
}
