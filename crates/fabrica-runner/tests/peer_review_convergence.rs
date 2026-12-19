#![cfg(unix)]

use chrono::{DateTime, Utc};
use fabrica_agent::local_check::SystemLocalCheckRunner;
use fabrica_agent::runner::{CycleOutcome, IssueAgentRunner, RunnerContext, RunnerPorts};
use fabrica_agent::runtime::SystemAgentRuntime;
use fabrica_copilot::agent_adapter::CopilotStageRunner;
use fabrica_copilot::harness::CopilotStageHarness;
use fabrica_core::agent::{
    BacklogTarget, LABEL_NEEDS_HUMAN, LABEL_NEEDS_REVIEW, LABEL_NEEDS_TRIAGE,
};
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
use std::collections::{HashMap, HashSet};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use tempfile::tempdir;
use tokio::sync::watch;

#[path = "support/delivery.rs"]
mod delivery;
#[path = "support/exec.rs"]
mod exec;
#[path = "support/webhook_parity.rs"]
mod webhook_parity;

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

fn seed_origin_and_two_clones() -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
    seed_origin_and_two_clones_with_branch("main")
}

fn seed_origin_and_two_clones_with_branch(
    default_branch: &str,
) -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
    let root = tempdir().unwrap();
    let origin = root.path().join("origin.git");
    let seed = root.path().join("seed");
    let clone_author = root.path().join("clone-author");
    let clone_peer = root.path().join("clone-peer");

    std::fs::create_dir_all(&origin).unwrap();
    std::fs::create_dir_all(&seed).unwrap();
    run_git(
        &origin,
        &[
            "init",
            "--bare",
            &format!("--initial-branch={default_branch}"),
        ],
    );
    run_git(
        &seed,
        &["init", &format!("--initial-branch={default_branch}")],
    );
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
    run_git(&seed, &["push", "-u", "origin", default_branch]);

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
    behind_head: Option<String>,
    review_decision: Option<String>,
}

impl MockPrRecord {
    fn closing_issues(&self) -> Value {
        let nodes: Vec<_> = self.body.lines().filter_map(|line| {
            let number = line.strip_prefix("Closes #")?.parse::<u64>().ok()?;
            Some(json!({"number":number,"repository":{"nameWithOwner":"example-org/example-repo"}}))
        }).collect();
        json!({"totalCount": nodes.len(), "pageInfo": {"hasNextPage":false}, "nodes":nodes})
    }

    fn mergeable_state_for(&self, origin: &Path, head_sha: &str) -> &str {
        if self.behind_head.as_deref() == Some(head_sha) {
            "behind"
        } else if self.mergeable_state == "dirty"
            && run_git_bare(origin, &["merge-base", head_sha, &self.base_ref])
                == run_git_bare(origin, &["rev-parse", &self.base_ref])
        {
            "clean"
        } else {
            &self.mergeable_state
        }
    }
}

type CreatedIssueTuple = (u64, String, String, Vec<String>, Vec<String>);

struct SharedGitHubState {
    origin_dir: PathBuf,
    backlog_body: String,
    lock_ref_sha: Option<String>,
    lock_commits: HashMap<String, (String, String)>,
    issues: HashMap<u64, (String, String, Vec<String>, Vec<String>)>,
    closed_issues: HashSet<u64>,
    timelines: HashMap<u64, Vec<Value>>,
    prs: Vec<MockPrRecord>,
    merged_prs: Vec<(u64, String, String)>,
    deleted_remote_branches: Vec<String>,
    created_issues: Vec<CreatedIssueTuple>,
    next_issue_number: u64,
    reviews: HashMap<u64, Vec<Value>>,
    threads: HashMap<u64, Vec<Value>>,
    thread_replies: Vec<(String, String)>,
    resolved_threads: Vec<String>,
    comments: HashMap<u64, Vec<Value>>,
    check_runs_by_sha: HashMap<String, Vec<Value>>,
    statuses_by_sha: HashMap<String, Vec<Value>>,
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
    default_branch: String,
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
        if args[i].starts_with("/repos/")
            || matches!(args[i].as_str(), "/graphql" | "/user" | "/versions")
        {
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

        if method == "GET" && endpoint == "/versions" {
            return Ok(http_ok(json!(["2022-11-28"])));
        }
        if method == "GET"
            && endpoint.ends_with(&format!(
                "/rules/branches/{}?per_page=100",
                self.default_branch
            ))
        {
            return Ok(http_ok(delivery::rules()));
        }
        if method == "POST" && endpoint == "/graphql" {
            let payload = input.clone().unwrap_or_default();
            let query = payload["query"].as_str().unwrap_or("");
            if query.contains("DeliveryPage") {
                return Ok(http_ok(delivery::empty_pending()));
            }
            if query.contains("DeliveryPr") {
                let n = payload["variables"]["number"].as_u64().unwrap();
                let pr = st.prs.iter().find(|p| p.number == n).unwrap();
                let repo = "example-org/example-repo";
                return Ok(http_ok(
                    json!({"data":{"repository":{"nameWithOwner":repo,"pullRequest":{
                        "id":format!("PR_{n}"),"number":n,"state":"OPEN","title":pr.title,"body":pr.body,"isDraft":false,
                        "author":{"__typename":"User","login":pr.author},"headRepository":{"nameWithOwner":repo},
                        "headRefName":pr.head_ref,"headRefOid":st.resolve_branch_sha(&pr.head_ref),
                        "baseRefName":pr.base_ref,"baseRefOid":st.resolve_branch_sha(&pr.base_ref),
                        "closingIssuesReferences":pr.closing_issues(),
                        "labels":{"totalCount":pr.labels.len(),"nodes":pr.labels.iter().map(|l|json!({"name":l})).collect::<Vec<_>>()},
                        "assignees":{"totalCount":pr.assignees.len(),"nodes":pr.assignees.iter().map(|l|json!({"login":l})).collect::<Vec<_>>()},
                        "merged":false,"mergedAt":null,"mergeCommit":null,"autoMergeRequest":null,"mergeQueueEntry":null,
                        "timelineItems":{"updatedAt":"2026-12-10T15:00:00Z","pageCount":0,"nodes":[],"pageInfo":{"hasNextPage":false}}
                    }}}}),
                ));
            }
            if query.contains("DeliveryCapabilities") {
                return Ok(http_ok(delivery::target(&self.default_branch)));
            }
            if query.contains("owner { __typename }") && query.contains("blockedBy") {
                return Ok(http_ok(json!({
                    "data": {
                        "repository": {
                            "owner": { "__typename": "Organization" },
                            "issues": {
                                "nodes": [{ "blockedBy": { "totalCount": 0 } }]
                            }
                        }
                    }
                })));
            }
            if query.contains("reviewDecision") {
                let pr_num = payload["variables"]["number"].as_u64().unwrap();
                let pr = st.prs.iter().find(|p| p.number == pr_num).unwrap();
                return Ok(http_ok(json!({
                    "data": { "repository": { "pullRequest": {
                        "headRefOid": st.resolve_branch_sha(&pr.head_ref),
                        "reviewDecision": pr.review_decision,
                        "closingIssuesReferences": pr.closing_issues()
                    }}}
                })));
            }
            if query.contains("closingIssuesReferences") {
                let mut repo = json!({});
                for pr in &st.prs {
                    repo[format!("pr{}", pr.number)] =
                        json!({"closingIssuesReferences": pr.closing_issues()});
                }
                return Ok(http_ok(json!({"data":{"repository":repo}})));
            }
            if query.contains("reviewThreads") {
                let pr_num = payload["variables"]["number"].as_u64().unwrap_or(0);
                let nodes = st.threads.get(&pr_num).cloned().unwrap_or_default();
                return Ok(http_ok(json!({
                    "data": {
                        "repository": {
                            "pullRequest": {
                                "reviewThreads": { "pageInfo": { "hasNextPage": false }, "nodes": nodes }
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
                st.thread_replies.push((tid.clone(), body.clone()));
                for threads in st.threads.values_mut() {
                    for t in threads {
                        if t["id"].as_str() == Some(tid.as_str())
                            && let Some(nodes) = t["comments"]["nodes"].as_array_mut()
                        {
                            nodes.push(json!({
                                "id": format!("PRRC_reply_{}", nodes.len() + 1),
                                "databaseId": 900 + nodes.len(),
                                "author": { "login": self.actor_login },
                                "authorAssociation": "MEMBER",
                                "body": body,
                                "createdAt": "2026-12-10T21:00:30Z"
                            }));
                            t["comments"]["totalCount"] = json!(nodes.len());
                        }
                    }
                }
                return Ok(http_ok(json!({
                    "data": {
                        "addPullRequestReviewThreadReply": { "comment": { "id": "PRRC_reply" } }
                    }
                })));
            }
            if query.contains("resolveReviewThread") {
                let tid = payload["variables"]["threadId"]
                    .as_str()
                    .unwrap_or("")
                    .to_string();
                st.resolved_threads.push(tid.clone());
                for threads in st.threads.values_mut() {
                    for t in threads {
                        if t["id"].as_str() == Some(tid.as_str()) {
                            t["isResolved"] = json!(true);
                        }
                    }
                }
                return Ok(http_ok(json!({
                    "data": {
                        "resolveReviewThread": {
                            "thread": { "id": tid, "isResolved": true }
                        }
                    }
                })));
            }
            if query.contains("issueOrPullRequest") {
                let mut repo_obj = serde_json::Map::new();
                for token in query.split_whitespace() {
                    if let Some(alias) = token.strip_suffix(':')
                        && let Some(num_str) = alias.strip_prefix('i')
                        && let Ok(num) = num_str.parse::<u64>()
                    {
                        let node = if st.prs.iter().any(|pr| pr.number == num) {
                            json!({ "__typename": "PullRequest" })
                        } else if st.closed_issues.contains(&num) {
                            let mut issue_obj = json!({
                                "__typename": "Issue",
                                "state": "CLOSED",
                                "stateReason": "COMPLETED"
                            });
                            if query.contains("blockedBy") {
                                issue_obj["blockedBy"] = json!({
                                    "totalCount": 0,
                                    "pageInfo": { "hasNextPage": false, "endCursor": null },
                                    "nodes": []
                                });
                            }
                            issue_obj
                        } else if st.issues.contains_key(&num) {
                            let mut issue_obj = json!({
                                "__typename": "Issue",
                                "state": "OPEN",
                                "stateReason": null
                            });
                            if query.contains("blockedBy") {
                                issue_obj["blockedBy"] = json!({
                                    "totalCount": 0,
                                    "pageInfo": { "hasNextPage": false, "endCursor": null },
                                    "nodes": []
                                });
                            }
                            issue_obj
                        } else {
                            Value::Null
                        };
                        repo_obj.insert(alias.to_string(), node);
                    }
                }
                return Ok(http_ok(json!({
                    "data": { "repository": repo_obj }
                })));
            }
        }

        // Open PRs list
        if method == "GET" && endpoint.contains("/pulls?state=open") {
            let list: Vec<Value> = st
                .prs
                .iter()
                .filter(|pr| !st.merged_prs.iter().any(|(n, ..)| *n == pr.number))
                .map(|pr| {
                    let head_sha = st.resolve_branch_sha(&pr.head_ref);
                    json!({
                        "number": pr.number,
                        "title": pr.title,
                        "body": pr.body,
                        "state": "open",
                        "user": { "login": pr.author, "type": "User" },
                        "head": { "ref": pr.head_ref, "sha": head_sha, "repo":{"full_name":"example-org/example-repo"} },
                        "base": { "ref": pr.base_ref, "sha": "0".repeat(40), "repo":{"full_name":"example-org/example-repo"} },
                        "labels": pr.labels.iter().map(|l| json!({"name": l})).collect::<Vec<_>>(),
                        "assignees": pr.assignees.iter().map(|a| json!({"login": a, "type": "User"})).collect::<Vec<_>>(),
                        "mergeable": pr.mergeable,
                        "mergeable_state": pr.mergeable_state_for(&st.origin_dir, &head_sha),
                        "created_at": "2026-12-10T20:00:00Z"
                    })
                })
                .collect();
            return Ok(http_ok(Value::Array(list)));
        }

        // Merge pull request (Stage 6)
        if method == "PUT" && endpoint.contains("/pulls/") && endpoint.ends_with("/merge") {
            let pr_num: u64 = endpoint
                .split("/pulls/")
                .nth(1)
                .unwrap()
                .split('/')
                .next()
                .unwrap()
                .parse()
                .unwrap();
            let payload = input.unwrap();
            let merge_method = payload["merge_method"]
                .as_str()
                .unwrap_or("squash")
                .to_string();
            let expected_sha = payload["sha"].as_str().unwrap_or("");
            let pr = st
                .prs
                .iter()
                .find(|p| p.number == pr_num)
                .expect("PR exists")
                .clone();
            let live_sha = st.resolve_branch_sha(&pr.head_ref);
            assert_eq!(
                expected_sha, live_sha,
                "Stage 6 merge must pin expected head SHA"
            );
            run_git_bare(
                &st.origin_dir,
                &["update-ref", "refs/heads/main", &live_sha],
            );
            st.merged_prs.push((pr_num, merge_method, live_sha.clone()));
            return Ok(http_ok(json!({
                "sha": live_sha,
                "merged": true,
                "message": "Pull Request successfully merged"
            })));
        }

        // Delete remote feature branch ref after merge (Stage 6)
        if method == "DELETE" && endpoint.contains("/git/refs/heads/") {
            let branch = endpoint
                .split("/git/refs/heads/")
                .nth(1)
                .unwrap()
                .to_string();
            let _ = Command::new("git")
                .arg("--git-dir")
                .arg(&st.origin_dir)
                .args(["update-ref", "-d", &format!("refs/heads/{branch}")])
                .output();
            st.deleted_remote_branches.push(branch);
            return Ok(http_status(204, "No Content", json!({})));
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
                behind_head: None,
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

        // Update PR metadata (PATCH /repos/{owner}/{repo}/pulls/{pr_number})
        if method == "PATCH"
            && endpoint.contains("/pulls/")
            && !endpoint.ends_with("/merge")
            && !endpoint.contains("/reviews")
        {
            let pr_num: u64 = endpoint
                .split("/pulls/")
                .nth(1)
                .unwrap()
                .split(['/', '?'])
                .next()
                .unwrap()
                .parse()
                .unwrap();
            let payload = input.unwrap_or_default();
            let pr = st
                .prs
                .iter_mut()
                .find(|p| p.number == pr_num)
                .expect("PR must exist for PATCH");
            if let Some(title) = payload.get("title").and_then(Value::as_str) {
                pr.title = title.to_string();
            }
            if let Some(body) = payload.get("body").and_then(Value::as_str) {
                pr.body = body.to_string();
            }
            return Ok(http_ok(json!({
                "number": pr.number,
                "title": pr.title,
                "body": pr.body,
            })));
        }

        if method == "POST" && endpoint.ends_with("/pulls/100/requested_reviewers") {
            assert_eq!(input.unwrap(), json!({"reviewers": ["maintainer-alice"]}));
            return Ok(http_ok(json!({})));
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
                            "pageInfo": { "hasNextPage": false },
                            "totalCount": 1,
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
                "head": { "ref": pr.head_ref, "sha": head_sha, "repo":{"full_name":"example-org/example-repo"} },
                "base": { "ref": pr.base_ref, "sha": "0".repeat(40), "repo":{"full_name":"example-org/example-repo"} },
                "labels": pr.labels.iter().map(|l| json!({"name": l})).collect::<Vec<_>>(),
                "assignees": pr.assignees.iter().map(|a| json!({"login": a, "type": "User"})).collect::<Vec<_>>(),
                "mergeable": pr.mergeable,
                "mergeable_state": pr.mergeable_state_for(&st.origin_dir, &head_sha),
                "created_at": "2026-12-10T20:00:00Z"
            })));
        }

        // Check runs and commit statuses for a commit SHA or branch
        if method == "GET"
            && (endpoint.contains("/check-runs") || endpoint.ends_with("/status?per_page=100"))
        {
            let git_ref = endpoint
                .split("/commits/")
                .nth(1)
                .unwrap()
                .split('/')
                .next()
                .unwrap();
            if endpoint.ends_with("/status?per_page=100") {
                let statuses = st.statuses_by_sha.get(git_ref).cloned().unwrap_or_default();
                return Ok(http_ok(json!({ "statuses": statuses })));
            }
            let runs = st
                .check_runs_by_sha
                .get(git_ref)
                .cloned()
                .unwrap_or_default();
            return Ok(http_ok(json!({ "check_runs": runs })));
        }

        if method == "GET" && endpoint.ends_with("/issues?state=open&per_page=100") {
            let mut work = vec![json!({
                "number": 401, "state": "open", "title": "Update examples",
                "body": "Refresh the feature guide examples.", "pull_request": {}, "draft": true
            })];
            for (number, (title, body, ..)) in &st.issues {
                if !st.closed_issues.contains(number) {
                    work.push(json!({
                        "number": number, "state": "open", "title": title, "body": body
                    }));
                }
            }
            return Ok(http_ok(Value::Array(work)));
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
            return Ok(http_ok(json!({ "default_branch": self.default_branch })));
        }
        if method == "GET"
            && endpoint.starts_with("/repos/example-org/example-repo/commits/")
            && !endpoint.contains("/check-runs")
        {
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

        // Create follow-up issue (Stage 7)
        if method == "POST" && endpoint == "/repos/example-org/example-repo/issues" {
            let payload = input.unwrap();
            let title = payload["title"].as_str().unwrap_or("").to_string();
            let body = payload["body"].as_str().unwrap_or("").to_string();
            let labels: Vec<String> = payload["labels"].as_array().map_or_default(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(ToString::to_string))
                    .collect()
            });
            let assignees: Vec<String> = payload["assignees"].as_array().map_or_default(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(ToString::to_string))
                    .collect()
            });
            if st.next_issue_number == 0 {
                st.next_issue_number = 200;
            }
            let num = st.next_issue_number;
            st.next_issue_number += 1;
            st.created_issues
                .push((num, title, body, labels, assignees));
            return Ok(http_status(
                201,
                "Created",
                json!({
                    "number": num,
                    "html_url": format!("https://github.com/example-org/example-repo/issues/{num}")
                }),
            ));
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
                        "created_at": Utc::now()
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
                        "created_at": Utc::now()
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
            if method == "PATCH" && num != 1 {
                if input
                    .as_ref()
                    .and_then(|v| v["state"].as_str())
                    .is_some_and(|s| s.eq_ignore_ascii_case("closed"))
                {
                    st.closed_issues.insert(num);
                }
                return Ok(http_ok(json!({ "number": num, "state": "closed" })));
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
                let state_str = if st.closed_issues.contains(&num) {
                    "closed"
                } else {
                    "open"
                };
                return Ok(http_ok(json!({
                    "number": num,
                    "title": title,
                    "body": body,
                    "state": state_str,
                    "created_at": "2026-12-10T10:00:00Z",
                    "user": { "login": "maintainer-alice", "type": "User" },
                    "labels": labels.iter().map(|l| json!({"name": l})).collect::<Vec<_>>(),
                    "assignees": assignees.iter().map(|a| json!({"login": a, "type": "User"})).collect::<Vec<_>>()
                })));
            }
        }

        // GET /repos/{repo}/collaborators/{username}/permission
        if method == "GET"
            && let Some(rest) = endpoint
                .strip_prefix("/repos/example-org/example-repo/collaborators/")
                .and_then(|s| s.strip_suffix("/permission"))
        {
            let permission = if rest.eq_ignore_ascii_case("maintainer-alice") {
                "admin"
            } else {
                "read"
            };
            return Ok(http_ok(json!({ "permission": permission })));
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
    build_agent_runner_with_branch(
        actor_login,
        gh_token,
        clone_dir,
        wt_dir,
        copilot_script,
        gh_state,
        log_buf,
        shutdown_rx,
        "main",
    )
}

#[allow(clippy::too_many_arguments)]
fn build_agent_runner_with_branch(
    actor_login: &str,
    gh_token: &str,
    clone_dir: &Path,
    wt_dir: &Path,
    copilot_script: &Path,
    gh_state: Arc<Mutex<SharedGitHubState>>,
    log_buf: SharedBuffer,
    shutdown_rx: watch::Receiver<bool>,
    default_branch: &str,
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
        default_branch: default_branch.into(),
        actor_login: actor_login.to_string(),
        expected_token: gh_token.to_string(),
        state: gh_state,
    };
    let gh_client = Arc::new(
        GhClient::with_executor(mock_gh, Some(SecretString::new(gh_token)), redactor)
            .without_sleep(),
    );

    let wt_mgr = WorktreeManager::new(clone_dir, wt_dir, &[])
        .unwrap()
        .with_default_branch(default_branch);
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
        default_branch: default_branch.to_string(),
        backlog_target: BacklogTarget::Issue { issue_number: 1 },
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
            Some(default_branch.to_string()),
            InstantLockRuntime,
        )),
        git: Arc::new(GitWorkspaceAdapter::new(clone_dir, wt_mgr)),
        decomposition_planner: Arc::new(fabrica_stage_decomposition::SplitPlanner),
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
    converge_after_main_advances(BaseAdvance::RequiredAfterApproval).await;
}

#[tokio::test]
async fn stage5c_merges_clean_peer_approved_head_without_sync_when_main_advances() {
    converge_after_main_advances(BaseAdvance::Clean).await;
}

#[tokio::test]
async fn stage5c_known_conflict_and_one_finding_need_only_two_reviews() {
    converge_after_main_advances(BaseAdvance::ConflictBeforeFeedback).await;
}

#[tokio::test]
async fn stage5c_conflict_after_approval_requires_a_third_review() {
    converge_after_main_advances(BaseAdvance::ConflictAfterApproval).await;
}

#[derive(PartialEq, Eq)]
enum BaseAdvance {
    Clean,
    ConflictBeforeFeedback,
    ConflictAfterApproval,
    RequiredAfterApproval,
}

async fn review_synced_head(
    author: &mut IssueAgentRunner,
    peer: &mut IssueAgentRunner,
    github: &Mutex<SharedGitHubState>,
) {
    let CycleOutcome::PrAwaitingReview { head_sha, .. } = author.run_once().await.unwrap() else {
        panic!("a new head after sync requires fresh review");
    };
    {
        let mut state = github.lock().unwrap();
        assert_eq!(state.merged_prs, []);
        assert!(state.prs[0].labels.iter().any(|l| l == LABEL_NEEDS_REVIEW));
        assert_eq!(state.prs[0].review_decision.as_deref(), Some("APPROVED"));
        assert_ne!(state.reviews[&100].last().unwrap()["commit_id"], head_sha);
        state.check_runs_by_sha.insert(
            head_sha.clone(),
            vec![json!({
                "id": 5, "name": "CI", "status": "completed", "conclusion": "success"
            })],
        );
    }
    assert_eq!(
        peer.run_once().await.unwrap(),
        CycleOutcome::PeerReviewSubmitted {
            pr_number: 100,
            verdict: ReviewVerdict::Approve,
            needs_review_removed: true,
        }
    );
    assert_eq!(
        github.lock().unwrap().reviews[&100].last().unwrap()["commit_id"],
        head_sha
    );
}

async fn converge_after_main_advances(advance: BaseAdvance) {
    let (repo_tmp, origin, clone_author, clone_peer) = seed_origin_and_two_clones();
    let wt_tmp = tempdir().unwrap();
    let bin_tmp = tempdir().unwrap();

    // Fake copilot script dispatched by stage header inside prompt.md; verifies --no-custom-instructions on Stage 4!
    let review_counter_file = bin_tmp.path().join("review_count");
    let copilot_script = write_exec_script(
        bin_tmp.path(),
        "fake-copilot",
        &r###"#!/bin/sh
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
  grep -q 'review:1' "$PROMPT_FILE"
  grep -q 'src/outside.rs:99' "$PROMPT_FILE"
  printf 'pub fn base() -> i32 { 1 }\npub fn feature() -> i32 { 42 }\n' > "$WORKDIR/src/lib.rs"
  git -C "$WORKDIR" add src/lib.rs
  git -C "$WORKDIR" commit -q -m "fix: return 42 per peer review"
  cat <<'EOF'
{"type":"assistant.message","data":{"content":"<!-- fabrica:output:start -->\n```json\n{\"schema_version\":1,\"stage\":\"feedback\",\"summary\":\"Updated return value to 42\",\"status\":\"addressed\",\"dispositions\":[{\"thread_id\":\"PRRT_1_0\",\"action\":\"implemented\",\"rationale\":\"Updated feature() to return 42.\",\"commit_sha\":\"fixed\"},{\"thread_id\":\"review:1\",\"action\":\"deferred\",\"rationale\":\"Out-of-diff note deferred for Stage 7 follow-up.\",\"commit_sha\":null}],\"commits_created\":true,\"blocking_reason\":null}\n```\n<!-- fabrica:output:end -->"}}
EOF
elif grep -q 'stage (`conflict_resolution`)' "$PROMPT_FILE"; then
  grep -q '^<<<<<<<' "$WORKDIR/src/lib.rs"
  # Simulate a concurrent refresh of origin/main after Stage 5c pinned the merge.
  target=$(git -C "$WORKDIR" rev-parse MERGE_HEAD)
  advanced=$(git -C "$WORKDIR" commit-tree "$target^{tree}" -p "$target" -m "chore: advance main")
  git -C "$WORKDIR" update-ref refs/remotes/origin/main "$advanced" "$target"
  grep -q "$(git -C "$WORKDIR" rev-parse HEAD)" "$PROMPT_FILE"
  grep -q "git merge-base --is-ancestor $target HEAD" "$PROMPT_FILE"
  printf 'pub fn base() -> i32 { 1 }\npub fn other() {}\npub fn feature() -> i32 { 42 }\n' > "$WORKDIR/src/lib.rs"
  git -C "$WORKDIR" add src/lib.rs
  git -C "$WORKDIR" commit -q -m "fix: keep both changes"
  cat <<'EOF'
{"type":"assistant.message","data":{"content":"<!-- fabrica:output:start -->\n```json\n{\"schema_version\":1,\"stage\":\"conflict_resolution\",\"summary\":\"Kept both functions\",\"status\":\"resolved\",\"resolved_files\":[{\"path\":\"src/lib.rs\",\"resolution_summary\":\"Preserved both functions\"}],\"tests_run\":[],\"blocking_reason\":null}\n```\n<!-- fabrica:output:end -->"}}
EOF
elif grep -q 'stage (`followup`)' "$PROMPT_FILE"; then
  grep -q 'issue #13 .*Dependent story' "$PROMPT_FILE"
  grep -q 'PR #401 .*Refresh the feature guide examples' "$PROMPT_FILE"
  cat <<'EOF'
{"type":"assistant.message","data":{"content":"<!-- fabrica:output:start -->\n```json\n{\"schema_version\":1,\"stage\":\"followup\",\"summary\":\"PR #401 covers examples, not the return-value convention.\",\"proposals\":[{\"open_work_check\":\"distinct\",\"category\":\"conventions\",\"title\":\"Document feature return-value invariant in src/AGENTS.md\",\"rationale\":\"Peer review flagged undocumented return-value convention.\",\"subsystems\":[\"agent\",\"docs\"],\"body_markdown\":\"## Context\\n\\nDocument the feature() invariant in src/AGENTS.md.\",\"source_refs\":[\"PR #100 review thread PRRT_1_0\"]}]}\n```\n<!-- fabrica:output:end -->"}}
EOF
else
  exit 1
fi
"###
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
    issues.insert(
        13,
        (
            "Dependent story".to_string(),
            "## Subsystems\n\n`agent`\n".to_string(),
            vec![],
            vec![],
        ),
    );
    issues.insert(
        14,
        (
            "Multi-prereq story".to_string(),
            "## Subsystems\n\n`agent`\n".to_string(),
            vec![],
            vec![],
        ),
    );
    issues.insert(
        99,
        (
            "Other open prerequisite".to_string(),
            "## Subsystems\n\n`agent`\n".to_string(),
            vec![],
            vec![],
        ),
    );

    let gh_state = Arc::new(Mutex::new(SharedGitHubState {
        origin_dir: origin.clone(),
        backlog_body: "| # | Work item | Subsystems | Owner | Outcome | Prerequisite |\n\
|---|---|---|---|---|---|\n\
| 12 | #12 Implement feature | `agent` | | Ready | None |\n\
| 13 | #13 Dependent story | `agent` | | Blocked | #12 |\n\
| 14 | #14 Multi-prereq story | `agent` | | Blocked | #12, #99 |\n\
| bad | malformed row preserved untouched | `agent` | | Notes | TBD |\n"
            .to_string(),
        lock_ref_sha: None,
        lock_commits: HashMap::new(),
        issues,
        closed_issues: HashSet::new(),
        timelines: HashMap::new(),
        prs: vec![],
        merged_prs: vec![],
        deleted_remote_branches: vec![],
        created_issues: vec![],
        next_issue_number: 200,
        reviews: HashMap::new(),
        threads: HashMap::new(),
        thread_replies: vec![],
        resolved_threads: vec![],
        comments: HashMap::new(),
        check_runs_by_sha: HashMap::new(),
        statuses_by_sha: HashMap::new(),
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

    if advance == BaseAdvance::ConflictBeforeFeedback {
        assert_eq!(peer.run_once().await.unwrap(), CycleOutcome::Idle);
        let state = gh_state.lock().unwrap();
        assert_eq!(state.submitted_review_payloads, []);
        assert!(state.tokens_seen.iter().any(|(actor, request)| {
            actor == "agent-betty"
                && request.ends_with(&format!("/{sha_v1}/check-runs?per_page=100"))
        }));
        assert!(!state.tokens_seen.iter().any(|(actor, request)| {
            actor == "agent-betty" && request.ends_with("/issues/100/assignees")
        }));
    }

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

    // #969: the base conflict is already known when the author addresses the finding.
    if advance == BaseAdvance::ConflictBeforeFeedback {
        std::fs::write(
            clone_peer.join("src/lib.rs"),
            "pub fn base() -> i32 { 1 }\npub fn other() {}\n",
        )
        .unwrap();
        run_git(&clone_peer, &["commit", "-am", "feat: add other function"]);
        run_git(&clone_peer, &["push", "origin", "main"]);
        gh_state.lock().unwrap().prs[0].mergeable_state = "dirty".into();
    }

    // 4. Only release the corrected head after any known conflict is resolved.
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
    if advance == BaseAdvance::ConflictBeforeFeedback {
        let source = run_git_bare(&origin, &["show", &format!("{sha_v2}:src/lib.rs")]);
        assert!(source.contains("pub fn other()"));
        assert!(source.contains("pub fn feature() -> i32 { 42 }"));
        gh_state.lock().unwrap().prs[0].mergeable_state = "clean".into();
    }
    assert_eq!(
        gh_state.lock().unwrap().thread_replies.len(),
        1,
        "Stage 5a must post itemized review thread reply"
    );
    assert_eq!(
        gh_state.lock().unwrap().resolved_threads,
        vec!["PRRT_1_0".to_string()],
        "Stage 5a must resolve addressed review threads via GraphQL resolveReviewThread"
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
        }), json!({
            "id": 3, "name": "fabrica/human-merge-gate", "status": "completed", "conclusion": "action_required"
        }), json!({
            "id": 4, "name": "fabrica/peer-review", "status": "in_progress"
        })],
    );
    gh_state.lock().unwrap().statuses_by_sha.insert(
        sha_v2.clone(),
        vec![json!({
            "id": 2, "context": "CI", "state": "pending"
        })],
    );
    assert_eq!(peer.run_once().await.unwrap(), CycleOutcome::Idle);
    gh_state.lock().unwrap().statuses_by_sha.insert(
        sha_v2.clone(),
        vec![json!({
            "id": 2, "context": "CI", "state": "success"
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

    // 6. A new conflict or a required update invalidates the approved head.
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
    if advance == BaseAdvance::ConflictAfterApproval {
        std::fs::write(
            advancer.join("src/lib.rs"),
            "pub fn base() -> i32 { 1 }\npub fn other() {}\n",
        )
        .unwrap();
        run_git(&advancer, &["commit", "-am", "feat: add other function"]);
    } else {
        std::fs::write(advancer.join("CHANGELOG.md"), "# Changelog\n").unwrap();
        run_git(&advancer, &["add", "CHANGELOG.md"]);
        run_git(&advancer, &["commit", "-m", "docs: add changelog"]);
    }
    run_git(&advancer, &["push", "origin", "main"]);
    let late = matches!(
        advance,
        BaseAdvance::RequiredAfterApproval | BaseAdvance::ConflictAfterApproval
    );
    if advance == BaseAdvance::RequiredAfterApproval {
        gh_state.lock().unwrap().prs[0].behind_head = Some(sha_v2.clone());
    } else if advance == BaseAdvance::ConflictAfterApproval {
        gh_state.lock().unwrap().prs[0].mergeable_state = "dirty".into();
    }
    if late {
        review_synced_head(&mut author, &mut peer, &gh_state).await;
    }

    // 7. Author resumes PR #100, syncs only if required and completes Stages 6 and 7.
    let converged = author.run_once().await.unwrap();
    let merge_commit_sha = match converged {
        CycleOutcome::PrMergedAndCompleted {
            issue_number: 12,
            pr_number: 100,
            merge_commit_sha,
            backlog_updated: true,
            followup_issues_filed: 1,
        } => merge_commit_sha,
        other => panic!("expected PrMergedAndCompleted after Stages 5c-7, got {other:?}"),
    };

    // Verify sync attempt marker, PR merge, issue closure, Backlog unblocking + malformed row preservation,
    // and Stage 7 needs-triage follow-up creation without inserting into Backlog!
    {
        let st = gh_state.lock().unwrap();
        // Only the exact commit approved by the peer can be merged.
        let approval = st.reviews[&100].last().unwrap();
        assert_eq!(approval["state"], "APPROVED");
        assert_eq!(approval["commit_id"], merge_commit_sha);
        assert!(!st.prs[0].labels.iter().any(|l| l == LABEL_NEEDS_REVIEW));
        let pr_comments = st.comments.get(&100).unwrap();
        assert_eq!(st.submitted_review_payloads.len(), if late { 3 } else { 2 });
        assert_eq!(
            std::fs::read_to_string(&review_counter_file).unwrap(),
            st.submitted_review_payloads.len().to_string()
        );
        assert_eq!(
            st.tokens_seen
                .iter()
                .filter(|(_, request)| request.starts_with("POST ")
                    && request.ends_with("/pulls/100/reviews"))
                .count(),
            st.submitted_review_payloads.len()
        );
        assert_eq!(merge_commit_sha != sha_v2, late);
        if advance == BaseAdvance::Clean {
            assert!(
                !pr_comments
                    .iter()
                    .any(|c| c["body"].as_str().unwrap_or("").contains("type=sync"))
            );
        } else {
            assert!(pr_comments.iter().any(|c| {
                c["body"]
                    .as_str()
                    .unwrap_or("")
                    .contains(&format!("type=sync count=1 head={merge_commit_sha}"))
            }));
        }
        assert_eq!(st.merged_prs.len(), 1);
        assert_eq!(st.merged_prs[0].0, 100);
        assert_eq!(st.merged_prs[0].1, "squash");
        assert_eq!(st.deleted_remote_branches, vec![pr_branch.clone()]);
        assert!(st.closed_issues.contains(&12));

        // Backlog row #12 removed, #13 unblocked to None, #14 stripped to #99, malformed row preserved verbatim!
        assert!(!st.backlog_body.contains("| 12 |"));
        assert!(
            st.backlog_body
                .contains("| 13 | #13 Dependent story | `agent` | | Blocked | None |")
        );
        assert!(
            st.backlog_body
                .contains("| 14 | #14 Multi-prereq story | `agent` | | Blocked | #99 |")
        );
        assert!(
            st.backlog_body
                .contains("| bad | malformed row preserved untouched | `agent` | | Notes | TBD |")
        );
        assert!(
            !st.backlog_body.contains("#200"),
            "Stage 7 follow-up issues must never be inserted into Backlog Issue #1"
        );
        assert!(st.lock_ref_sha.is_none(), "Backlog lock must be released");

        // Stage 7 filed 1 `needs-triage` `conventions` follow-up issue assigned to maintainer-alice
        assert_eq!(st.created_issues.len(), 1);
        let (f_num, f_title, f_body, f_labels, f_assignees) = &st.created_issues[0];
        assert_eq!(*f_num, 200);
        assert!(f_title.contains("src/AGENTS.md"));
        assert!(f_body.contains("`conventions`"));
        assert!(f_body.contains("#12"));
        assert!(f_body.contains("PR #100"));
        assert_eq!(f_labels, &vec![LABEL_NEEDS_TRIAGE.to_string()]);
        assert_eq!(f_assignees, &vec!["maintainer-alice".to_string()]);
    }

    // Verify cross-agent deterministic issue_trace_id correlation and zero token leakage in NDJSON logs
    let expected_trace = compute_issue_trace_id("example-org/example-repo", 12);
    let author_log_str = String::from_utf8(author_logs.0.lock().unwrap().clone()).unwrap();
    let peer_log_str = String::from_utf8(peer_logs.0.lock().unwrap().clone()).unwrap();
    assert!(author_log_str.contains(&expected_trace));
    assert!(peer_log_str.contains(&expected_trace));
    assert!(peer_log_str.contains("\"event\":\"review.submitted\""));
    let claims: Vec<Value> = peer_log_str
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|event| event["event"] == "work.claimed" && event["tier"] == 2)
        .collect();
    assert_eq!(claims.len(), if late { 3 } else { 2 });
    assert_eq!(claims[0]["head_sha"], sha_v1);
    assert_eq!(claims[1]["head_sha"], sha_v2);
    assert_eq!(claims.last().unwrap()["head_sha"], merge_commit_sha);
    assert!(author_log_str.contains("\"event\":\"feedback.completed\""));
    assert!(author_log_str.contains("\"check_kind\":\"commit_status\""));
    assert!(!author_log_str.contains("\"check_name\":\"fabrica/"));
    assert!(author_log_str.contains("\"event\":\"pr.merged\""));
    assert!(author_log_str.contains("\"event\":\"backlog.updated\""));
    assert!(author_log_str.contains("\"event\":\"issue.completed\""));
    if advance == BaseAdvance::Clean {
        assert!(author_log_str.lines().any(|line| {
            line.contains("\"event\":\"issue.completed\"") && line.contains("\"sync_attempts\":0")
        }));
    }
    assert!(!author_log_str.contains("gho_synthetic_author_token_11111"));
    assert!(!peer_log_str.contains("gho_synthetic_peer_token_22222"));

    // Zero leftover worktrees AND zero leftover local feature branches for either agent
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
    let author_branches = run_git(&clone_author, &["branch", "--list", "issue/*"]);
    assert!(
        author_branches.is_empty(),
        "local feature branch must be deleted after Stage 7, found: {author_branches}"
    );
}

#[tokio::test]
async fn two_agents_stop_at_stage6_human_merge_gate_for_reserved_paths_webhook_parity() {
    let polling = Box::pin(reserved_path_handoff(false)).await;
    let assisted = Box::pin(reserved_path_handoff(true)).await;
    for (assignments, actor) in polling.iter().zip(["agent-adam", "agent-betty"]) {
        assert_eq!(
            assignments.iter().filter(|login| *login == actor).count(),
            1
        );
    }
    assert_eq!(assisted, polling);
}

async fn reserved_path_handoff(webhooks: bool) -> [Vec<String>; 2] {
    let (_repo_tmp, origin, clone_author, clone_peer) = seed_origin_and_two_clones();
    let wt_tmp = tempdir().unwrap();
    let bin_tmp = tempdir().unwrap();

    // Author implements a change touching `.fabrica/config.yml` (reserved path in merge.require_human_paths).
    let copilot_script = write_exec_script(
        bin_tmp.path(),
        "fake-copilot-reserved",
        r#"#!/bin/sh
set -e
WORKDIR=""
USAGE_FILE=""
PROMPT_ARG=""
while [ $# -gt 0 ]; do
  case "$1" in
    -C) WORKDIR="$2"; shift 2 ;;
    --usage-output-file) USAGE_FILE="$2"; shift 2 ;;
    -p) PROMPT_ARG="$2"; shift 2 ;;
    *) shift 1 ;;
  esac
done
printf '{"input_tokens":80,"output_tokens":30,"ai_credits":0.1}\n' > "$USAGE_FILE"
PROMPT_FILE=$(printf '%s' "$PROMPT_ARG" | sed 's/.* in //; s/\.$//')

if grep -q 'stage (`readiness`)' "$PROMPT_FILE"; then
  cat <<'EOF'
{"type":"assistant.message","data":{"content":"<!-- fabrica:output:start -->\n```json\n{\"schema_version\":1,\"stage\":\"readiness\",\"summary\":\"Ready\",\"verdict\":\"ready\",\"questions\":[],\"resolution_evidence\":[],\"complexity_rationale\":null,\"suggested_subtasks\":[],\"acceptance_criteria_checked\":[\"Config\"],\"assumptions\":[]}\n```\n<!-- fabrica:output:end -->"}}
EOF
elif grep -q 'stage (`implementation`)' "$PROMPT_FILE"; then
  printf 'pub fn base() -> i32 { 1 }\npub fn feature() -> i32 { 42 }\n' > "$WORKDIR/src/lib.rs"
  printf '\n# tuned comment\n' >> "$WORKDIR/.fabrica/config.yml"
  git -C "$WORKDIR" add src/lib.rs .fabrica/config.yml
  git -C "$WORKDIR" commit -q -m "chore(config): touch fabrica config"
  cat <<'EOF'
{"type":"assistant.message","data":{"content":"<!-- fabrica:output:start -->\n```json\n{\"schema_version\":1,\"stage\":\"implementation\",\"summary\":\"Updated config\",\"status\":\"completed\",\"commit_summary\":\"chore(config): touch fabrica config\",\"pr_title\":\"chore(config): touch fabrica config\",\"pr_summary_bullets\":[\"Update .fabrica/config.yml\"],\"tests_run\":[],\"blocking_reason\":null}\n```\n<!-- fabrica:output:end -->"}}
EOF
elif grep -q 'stage (`review`)' "$PROMPT_FILE"; then
  cat <<'EOF'
{"type":"assistant.message","data":{"content":"<!-- fabrica:output:start -->\n```json\n{\"schema_version\":1,\"stage\":\"review\",\"summary\":\"LGTM\",\"verdict\":\"approve\",\"review_body\":\"Looks good for human merge gate.\",\"findings\":[]}\n```\n<!-- fabrica:output:end -->"}}
EOF
else
  exit 1
fi
"#,
    );

    let mut issues = HashMap::new();
    issues.insert(
        20,
        (
            "Update fabrica config".to_string(),
            "## Subsystems\n\n`config`\n".to_string(),
            vec![],
            vec![],
        ),
    );
    issues.insert(
        21,
        (
            "Dependent config consumer".to_string(),
            "## Subsystems\n\n`agent`\n".to_string(),
            vec![LABEL_NEEDS_TRIAGE.to_string()],
            vec![],
        ),
    );
    let gh_state = Arc::new(Mutex::new(SharedGitHubState {
        origin_dir: origin.clone(),
        backlog_body: "| # | Work item | Subsystems | Owner | Outcome | Prerequisite |\n|---|---|---|---|---|---|\n| 20 | #20 Update fabrica config | `config` | | Ready | None |\n| 21 | #21 Dependent config consumer | `agent` | | Blocked on prerequisites | #20 |\n".to_string(),
        lock_ref_sha: None,
        lock_commits: HashMap::new(),
        issues,
        closed_issues: HashSet::new(),
        timelines: HashMap::new(),
        prs: vec![],
        merged_prs: vec![],
        deleted_remote_branches: vec![],
        created_issues: vec![],
        next_issue_number: 300,
        reviews: HashMap::new(),
        threads: HashMap::new(),
        thread_replies: vec![],
        resolved_threads: vec![],
        comments: HashMap::new(),
        check_runs_by_sha: HashMap::new(),
        statuses_by_sha: HashMap::new(),
        submitted_review_payloads: vec![],
        tokens_seen: vec![],
    }));

    let (_tx, rx) = watch::channel(false);
    let author_logs = SharedBuffer::default();
    let peer_logs = SharedBuffer::default();
    let mut author = build_agent_runner(
        "agent-adam",
        "gho_synthetic_author_token_33333",
        &clone_author,
        &wt_tmp.path().join("wt-author"),
        &copilot_script,
        gh_state.clone(),
        author_logs.clone(),
        rx.clone(),
    );
    let peer = build_agent_runner(
        "agent-betty",
        "gho_synthetic_peer_token_44444",
        &clone_peer,
        &wt_tmp.path().join("wt-peer"),
        &copilot_script,
        gh_state.clone(),
        peer_logs,
        rx,
    );

    // 1. Author opens PR #100 touching `.fabrica/config.yml`
    let branch = match author.run_once().await.unwrap() {
        CycleOutcome::PrOpened {
            issue_number: 20,
            pr_number: 100,
            branch,
            ..
        } => branch,
        other => panic!("expected PrOpened, got {other:?}"),
    };
    let head_sha = run_git_bare(&origin, &["rev-parse", &format!("refs/heads/{branch}")]);
    let mut peer = webhook_parity::wait_for_external_ci(peer, &gh_state, &head_sha, webhooks).await;
    gh_state.lock().unwrap().check_runs_by_sha.insert(
        head_sha,
        vec![json!({
            "id": 1,
            "name": "CI",
            "status": "completed",
            "conclusion": "success",
            "started_at": "2026-12-10T21:00:00Z",
            "completed_at": "2026-12-10T21:01:00Z"
        })],
    );

    // 2. Peer approves PR #100
    assert_eq!(
        peer.run_once().await.unwrap(),
        CycleOutcome::PeerReviewSubmitted {
            pr_number: 100,
            verdict: ReviewVerdict::Approve,
            needs_review_removed: true,
        }
    );

    // 3. Author resumes PR #100 -> Stage 6 human reserved-path gate halts BEFORE merge!
    let handoff = author.run_once().await.unwrap();
    assert_eq!(
        handoff,
        CycleOutcome::HandedOffForHumanMerge {
            issue_number: 20,
            pr_number: 100,
            matched_paths: vec![".fabrica/config.yml".to_string()],
            has_label: false,
            assigned_to: Some("maintainer-alice".to_string()),
        }
    );

    {
        let st = gh_state.lock().unwrap();
        assert!(st.merged_prs.is_empty(), "reserved-path PR must NOT merge");
        assert!(!st.closed_issues.contains(&20));
        let (_, _, issue_labels, issue_assignees) = &st.issues[&20];
        assert!(issue_labels.iter().any(|l| l == LABEL_NEEDS_HUMAN));
        assert_eq!(issue_assignees, &vec!["maintainer-alice".to_string()]);
        let pr = st.prs.iter().find(|p| p.number == 100).unwrap();
        assert!(pr.labels.iter().any(|l| l == LABEL_NEEDS_HUMAN));
        assert!(
            st.backlog_body
                .contains("| 20 | #20 Update fabrica config | `config` | | Ready for human merge: PR #100 | None |")
        );
        assert!(st.comments.get(&100).unwrap().iter().any(|c| {
            c["body"]
                .as_str()
                .unwrap_or("")
                .contains(".fabrica/config.yml")
        }));
    }

    let author_log_str = String::from_utf8(author_logs.0.lock().unwrap().clone()).unwrap();
    assert!(author_log_str.contains("\"event\":\"pr.handoff_human_merge\""));
    assert_eq!(
        std::fs::read_dir(wt_tmp.path().join("wt-author"))
            .unwrap()
            .count(),
        0
    );
    assert!(
        run_git(&clone_author, &["branch", "--list", "issue/*"]).is_empty(),
        "local feature branch must be deleted on human merge handoff"
    );

    // 4. Human merges PR #100 and closes #20 -> next Stage 1 poll auto-reconciles #20,
    // removes its row under lock, unblocks #21 to `Ready for implementation`, and emits `backlog.reconciled`.
    {
        let mut st = gh_state.lock().unwrap();
        st.closed_issues.insert(20);
        st.prs.retain(|p| p.number != 100);
    }

    assert_eq!(author.run_once().await.unwrap(), CycleOutcome::Idle);
    {
        let st = gh_state.lock().unwrap();
        assert!(
            !st.backlog_body.contains("| 20 |"),
            "closed human-merged row #20 must be removed from Backlog Issue, got:\n{}",
            st.backlog_body
        );
        assert!(
            st.backlog_body.contains(
                "| 21 | #21 Dependent config consumer | `agent` | | Ready for implementation | None |"
            ),
            "downstream row #21 must have #20 cleared and Outcome transitioned, got:\n{}",
            st.backlog_body
        );
        assert!(st.lock_ref_sha.is_none(), "Backlog lock must be released");
    }
    let author_log_after = String::from_utf8(author_logs.0.lock().unwrap().clone()).unwrap();
    assert!(
        author_log_after.contains("\"event\":\"backlog.reconciled\""),
        "expected backlog.reconciled telemetry event in NDJSON logs"
    );
    let state = gh_state.lock().unwrap();
    [20, 100].map(|number| {
        state.timelines[&number]
            .iter()
            .filter(|entry| entry["event"] == "assigned")
            .map(|entry| entry["assignee"]["login"].as_str().unwrap().to_owned())
            .collect()
    })
}

#[tokio::test]
async fn stage7_output_validation_failure_recovers_gracefully_and_cleans_up() {
    let (_repo_tmp, origin, clone_author, clone_peer) = seed_origin_and_two_clones();
    let wt_tmp = tempdir().unwrap();
    let bin_tmp = tempdir().unwrap();

    // Fake copilot where Stage 7 (`followup`) returns unparseable output even on repair pass.
    let copilot_script = write_exec_script(
        bin_tmp.path(),
        "fake-copilot-bad-stage7",
        r#"#!/bin/sh
set -e
WORKDIR=""
USAGE_FILE=""
PROMPT_ARG=""
while [ $# -gt 0 ]; do
  case "$1" in
    -C) WORKDIR="$2"; shift 2 ;;
    --usage-output-file) USAGE_FILE="$2"; shift 2 ;;
    -p) PROMPT_ARG="$2"; shift 2 ;;
    *) shift 1 ;;
  esac
done
printf '{"input_tokens":80,"output_tokens":30,"ai_credits":0.1}\n' > "$USAGE_FILE"
PROMPT_FILE=$(printf '%s' "$PROMPT_ARG" | sed 's/.* in //; s/\.$//')

if grep -q 'stage (`readiness`)' "$PROMPT_FILE"; then
  cat <<'EOF'
{"type":"assistant.message","data":{"content":"<!-- fabrica:output:start -->\n```json\n{\"schema_version\":1,\"stage\":\"readiness\",\"summary\":\"Ready\",\"verdict\":\"ready\",\"questions\":[],\"resolution_evidence\":[],\"complexity_rationale\":null,\"suggested_subtasks\":[],\"acceptance_criteria_checked\":[\"Feature\"],\"assumptions\":[]}\n```\n<!-- fabrica:output:end -->"}}
EOF
elif grep -q 'stage (`implementation`)' "$PROMPT_FILE"; then
  printf 'pub fn base() -> i32 { 1 }\npub fn feature() -> i32 { 42 }\n' > "$WORKDIR/src/lib.rs"
  git -C "$WORKDIR" add src/lib.rs
  git -C "$WORKDIR" commit -q -m "feat: implement story 30"
  cat <<'EOF'
{"type":"assistant.message","data":{"content":"<!-- fabrica:output:start -->\n```json\n{\"schema_version\":1,\"stage\":\"implementation\",\"summary\":\"Done\",\"status\":\"completed\",\"commit_summary\":\"feat: implement story 30\",\"pr_title\":\"feat: implement story 30\",\"pr_summary_bullets\":[\"Add feature\"],\"tests_run\":[],\"blocking_reason\":null}\n```\n<!-- fabrica:output:end -->"}}
EOF
elif grep -q 'stage (`review`)' "$PROMPT_FILE"; then
  cat <<'EOF'
{"type":"assistant.message","data":{"content":"<!-- fabrica:output:start -->\n```json\n{\"schema_version\":1,\"stage\":\"review\",\"summary\":\"LGTM\",\"verdict\":\"approve\",\"review_body\":\"Approved.\",\"findings\":[]}\n```\n<!-- fabrica:output:end -->"}}
EOF
else
  # Both Stage 7 followup and its repair pass return malformed prose with no valid JSON!
  cat <<'EOF'
{"type":"assistant.message","data":{"content":"I forgot to emit structured JSON."}}
EOF
fi
"#,
    );

    let mut issues = HashMap::new();
    issues.insert(
        30,
        (
            "Story with broken Stage 7 output".to_string(),
            "## Subsystems\n\n`agent`\n".to_string(),
            vec![],
            vec![],
        ),
    );
    let gh_state = Arc::new(Mutex::new(SharedGitHubState {
        origin_dir: origin.clone(),
        backlog_body: "| # | Work item | Subsystems | Owner | Outcome | Prerequisite |\n|---|---|---|---|---|---|\n| 30 | #30 Story with broken Stage 7 output | `agent` | | Ready | None |\n".to_string(),
        lock_ref_sha: None,
        lock_commits: HashMap::new(),
        issues,
        closed_issues: HashSet::new(),
        timelines: HashMap::new(),
        prs: vec![],
        merged_prs: vec![],
        deleted_remote_branches: vec![],
        created_issues: vec![],
        next_issue_number: 400,
        reviews: HashMap::new(),
        threads: HashMap::new(),
        thread_replies: vec![],
        resolved_threads: vec![],
        comments: HashMap::new(),
        check_runs_by_sha: HashMap::new(),
        statuses_by_sha: HashMap::new(),
        submitted_review_payloads: vec![],
        tokens_seen: vec![],
    }));

    let (_tx, rx) = watch::channel(false);
    let author_logs = SharedBuffer::default();
    let mut author = build_agent_runner(
        "agent-adam",
        "gho_synthetic_author_token_55555",
        &clone_author,
        &wt_tmp.path().join("wt-author"),
        &copilot_script,
        gh_state.clone(),
        author_logs.clone(),
        rx.clone(),
    );
    let mut peer = build_agent_runner(
        "agent-betty",
        "gho_synthetic_peer_token_66666",
        &clone_peer,
        &wt_tmp.path().join("wt-peer"),
        &copilot_script,
        gh_state.clone(),
        SharedBuffer::default(),
        rx,
    );

    let branch = match author.run_once().await.unwrap() {
        CycleOutcome::PrOpened { branch, .. } => branch,
        other => panic!("expected PrOpened, got {other:?}"),
    };
    let head_sha = run_git_bare(&origin, &["rev-parse", &format!("refs/heads/{branch}")]);
    gh_state.lock().unwrap().check_runs_by_sha.insert(
        head_sha,
        vec![json!({
            "id": 1,
            "name": "CI",
            "status": "completed",
            "conclusion": "success",
            "started_at": "2026-12-10T21:00:00Z",
            "completed_at": "2026-12-10T21:01:00Z"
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

    // Author merges PR #100, updates backlog, hits terminal Stage 7 validation failure after repair,
    // logs error, posts brief note on closed issue #30, creates 0 follow-up issues, and cleans up!
    let outcome = author.run_once().await.unwrap();
    assert!(matches!(
        outcome,
        CycleOutcome::PrMergedAndCompleted {
            issue_number: 30,
            pr_number: 100,
            backlog_updated: true,
            followup_issues_filed: 0,
            ..
        }
    ));

    {
        let st = gh_state.lock().unwrap();
        assert_eq!(st.merged_prs.len(), 1);
        assert!(st.closed_issues.contains(&30));
        assert_eq!(st.created_issues.len(), 0);
        assert!(!st.backlog_body.contains("| 30 |"));
        assert!(st.comments.get(&30).unwrap().iter().any(|c| {
            c["body"]
                .as_str()
                .unwrap_or("")
                .contains("Stage 7 follow-up discovery")
        }));
    }

    let author_log_str = String::from_utf8(author_logs.0.lock().unwrap().clone()).unwrap();
    assert!(author_log_str.contains("\"event\":\"followup.failed\""));
    assert!(author_log_str.contains("\"event\":\"issue.completed\""));
    assert_eq!(
        std::fs::read_dir(wt_tmp.path().join("wt-author"))
            .unwrap()
            .count(),
        0
    );
    assert!(
        run_git(&clone_author, &["branch", "--list", "issue/*"]).is_empty(),
        "local feature branch must be deleted even on Stage 7 failure"
    );
}

#[tokio::test]
async fn non_main_default_branch_master_runs_stages_sync_and_merges() {
    let (repo_tmp, origin, clone_author, clone_peer) =
        seed_origin_and_two_clones_with_branch("master");
    let wt_tmp = tempdir().unwrap();
    let bin_tmp = tempdir().unwrap();

    // Fake copilot script that also asserts prompts reference origin/master rather than origin/main.
    let copilot_script = write_exec_script(
        bin_tmp.path(),
        "fake-copilot",
        r#"#!/bin/sh
set -eu
WORKDIR="$PWD"
USAGE_FILE=""
PROMPT_ARG=""
while [ $# -gt 0 ]; do
  case "$1" in
    -C) WORKDIR="$2"; shift 2 ;;
    --usage-output-file) USAGE_FILE="$2"; shift 2 ;;
    -p) PROMPT_ARG="$2"; shift 2 ;;
    *) shift 1 ;;
  esac
done
printf '{"input_tokens":80,"output_tokens":30,"ai_credits":0.1}\n' > "$USAGE_FILE"
PROMPT_FILE=$(printf '%s' "$PROMPT_ARG" | sed 's/.* in //; s/\.$//')

if grep -q 'origin/main' "$PROMPT_FILE"; then
  echo "ERROR: prompt unexpectedly referenced origin/main on a master repository" >&2
  exit 99
fi

if grep -q 'stage (`readiness`)' "$PROMPT_FILE"; then
  grep -q 'origin/master' "$PROMPT_FILE"
  cat <<'EOF'
{"type":"assistant.message","data":{"content":"<!-- fabrica:output:start -->\n```json\n{\"schema_version\":1,\"stage\":\"readiness\",\"summary\":\"Ready on master\",\"verdict\":\"ready\",\"questions\":[],\"resolution_evidence\":[],\"complexity_rationale\":null,\"suggested_subtasks\":[],\"acceptance_criteria_checked\":[\"Feature\"],\"assumptions\":[]}\n```\n<!-- fabrica:output:end -->"}}
EOF
elif grep -q 'stage (`implementation`)' "$PROMPT_FILE"; then
  grep -q 'origin/master' "$PROMPT_FILE"
  printf 'pub fn base() -> i32 { 1 }\npub fn feature() -> i32 { 42 }\n' > "$WORKDIR/src/lib.rs"
  git -C "$WORKDIR" add src/lib.rs
  git -C "$WORKDIR" commit -q -m "feat: implement story 40 on master"
  cat <<'EOF'
{"type":"assistant.message","data":{"content":"<!-- fabrica:output:start -->\n```json\n{\"schema_version\":1,\"stage\":\"implementation\",\"summary\":\"Done\",\"status\":\"completed\",\"commit_summary\":\"feat: implement story 40 on master\",\"pr_title\":\"feat: implement story 40 on master\",\"pr_summary_bullets\":[\"Add feature\"],\"tests_run\":[],\"blocking_reason\":null}\n```\n<!-- fabrica:output:end -->"}}
EOF
elif grep -q 'stage (`review`)' "$PROMPT_FILE"; then
  grep -q 'origin/master' "$PROMPT_FILE"
  grep -q 'Synthetic src subdirectory guide' "$PROMPT_FILE"
  cat <<'EOF'
{"type":"assistant.message","data":{"content":"<!-- fabrica:output:start -->\n```json\n{\"schema_version\":1,\"stage\":\"review\",\"summary\":\"LGTM on master\",\"verdict\":\"approve\",\"review_body\":\"Approved.\",\"findings\":[]}\n```\n<!-- fabrica:output:end -->"}}
EOF
else
  grep -q 'origin/master' "$PROMPT_FILE"
  cat <<'EOF'
{"type":"assistant.message","data":{"content":"<!-- fabrica:output:start -->\n```json\n{\"schema_version\":1,\"stage\":\"followup\",\"summary\":\"No follow-ups\",\"follow_up_issues\":[]}\n```\n<!-- fabrica:output:end -->"}}
EOF
fi
"#,
    );

    let mut issues = HashMap::new();
    issues.insert(
        40,
        (
            "Support non-main master branch".to_string(),
            "## Subsystems\n\n`agent`\n".to_string(),
            vec![],
            vec![],
        ),
    );
    let gh_state = Arc::new(Mutex::new(SharedGitHubState {
        origin_dir: origin.clone(),
        backlog_body: "| # | Work item | Subsystems | Owner | Outcome | Prerequisite |\n|---|---|---|---|---|---|\n| 40 | #40 Support non-main master branch | `agent` | | Ready | None |\n".to_string(),
        lock_ref_sha: None,
        lock_commits: HashMap::new(),
        issues,
        closed_issues: HashSet::new(),
        timelines: HashMap::new(),
        prs: vec![],
        merged_prs: vec![],
        deleted_remote_branches: vec![],
        created_issues: vec![],
        next_issue_number: 500,
        reviews: HashMap::new(),
        threads: HashMap::new(),
        thread_replies: vec![],
        resolved_threads: vec![],
        comments: HashMap::new(),
        check_runs_by_sha: HashMap::new(),
        statuses_by_sha: HashMap::new(),
        submitted_review_payloads: vec![],
        tokens_seen: vec![],
    }));

    let (_tx, rx) = watch::channel(false);
    let author_logs = SharedBuffer::default();
    let mut author = build_agent_runner_with_branch(
        "agent-adam",
        "gho_synthetic_author_token_77777",
        &clone_author,
        &wt_tmp.path().join("wt-author"),
        &copilot_script,
        gh_state.clone(),
        author_logs.clone(),
        rx.clone(),
        "master",
    );
    let mut peer = build_agent_runner_with_branch(
        "agent-betty",
        "gho_synthetic_peer_token_88888",
        &clone_peer,
        &wt_tmp.path().join("wt-peer"),
        &copilot_script,
        gh_state.clone(),
        SharedBuffer::default(),
        rx,
        "master",
    );

    // 1. Author claims issue #40, runs Stages 1–3 on `master`, opens PR #100 targeting `master`.
    let branch = match author.run_once().await.unwrap() {
        CycleOutcome::PrOpened {
            pr_number: 100,
            branch,
            ..
        } => branch,
        other => panic!(
            "expected PrOpened(#100), got {other:?}\nlogs:\n{}",
            String::from_utf8_lossy(&author_logs.0.lock().unwrap())
        ),
    };
    {
        let st = gh_state.lock().unwrap();
        assert_eq!(st.prs[0].base_ref, "master");
    }

    // 2. Peer reviews PR #100 on `master` (loads scoped guides from origin/master) and approves.
    let head_sha = run_git_bare(&origin, &["rev-parse", &format!("refs/heads/{branch}")]);
    gh_state.lock().unwrap().check_runs_by_sha.insert(
        head_sha.clone(),
        vec![json!({
            "id": 1,
            "name": "CI",
            "status": "completed",
            "conclusion": "success",
            "started_at": "2026-12-10T22:00:00Z",
            "completed_at": "2026-12-10T22:01:00Z"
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

    // 3. Strict protection requires the PR to include the new origin/master.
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
    std::fs::write(advancer.join("CHANGELOG.md"), "master update\n").unwrap();
    run_git(&advancer, &["add", "CHANGELOG.md"]);
    run_git(&advancer, &["commit", "-m", "chore: advance master"]);
    run_git(&advancer, &["push", "origin", "master"]);
    gh_state.lock().unwrap().prs[0].behind_head = Some(head_sha);
    review_synced_head(&mut author, &mut peer, &gh_state).await;

    let final_outcome = author.run_once().await.unwrap();
    assert!(
        matches!(
            final_outcome,
            CycleOutcome::PrMergedAndCompleted {
                issue_number: 40,
                pr_number: 100,
                backlog_updated: true,
                ..
            }
        ),
        "expected PrMergedAndCompleted on master, got {final_outcome:?}\nlogs:\n{}",
        String::from_utf8_lossy(&author_logs.0.lock().unwrap())
    );
    {
        let st = gh_state.lock().unwrap();
        let sync_comments = st.comments.get(&100).unwrap();
        assert!(sync_comments.iter().any(|c| {
            let body = c["body"].as_str().unwrap_or("");
            body.contains("`origin/master`") && !body.contains("`origin/main`")
        }));
        assert_eq!(st.merged_prs.len(), 1);
        assert!(st.closed_issues.contains(&40));
    }
}

#[tokio::test]
async fn stage5a_filters_superseded_changes_requested_and_prevents_stage4_ping_pong_with_human_review()
 {
    let (_repo_tmp, origin, clone_author, clone_peer) = seed_origin_and_two_clones();
    let wt_tmp = tempdir().unwrap();
    let bin_tmp = tempdir().unwrap();

    let review_counter_file = bin_tmp.path().join("review_count");
    let copilot_script = write_exec_script(
        bin_tmp.path(),
        "fake-copilot-no-ping-pong",
        &r#"#!/bin/sh
set -eu
WORKDIR="$PWD"
USAGE_FILE=""
PROMPT_ARG=""
while [ $# -gt 0 ]; do
  case "$1" in
    -C) WORKDIR="$2"; shift 2 ;;
    --usage-output-file) USAGE_FILE="$2"; shift 2 ;;
    -p) PROMPT_ARG="$2"; shift 2 ;;
    *) shift 1 ;;
  esac
done
printf '{"input_tokens":80,"output_tokens":30,"ai_credits":0.1}\n' > "$USAGE_FILE"
PROMPT_FILE=$(printf '%s' "$PROMPT_ARG" | sed 's/.* in //; s/\.$//')

if grep -q 'stage (`readiness`)' "$PROMPT_FILE"; then
  cat <<'EOF'
{"type":"assistant.message","data":{"content":"<!-- fabrica:output:start -->\n```json\n{\"schema_version\":1,\"stage\":\"readiness\",\"summary\":\"Ready\",\"verdict\":\"ready\",\"questions\":[],\"resolution_evidence\":[],\"complexity_rationale\":null,\"suggested_subtasks\":[],\"acceptance_criteria_checked\":[\"Feature\"],\"assumptions\":[]}\n```\n<!-- fabrica:output:end -->"}}
EOF
elif grep -q 'stage (`implementation`)' "$PROMPT_FILE"; then
  printf 'pub fn base() -> i32 { 1 }\npub fn feature() -> i32 { 42 }\n' > "$WORKDIR/src/lib.rs"
  git -C "$WORKDIR" add src/lib.rs
  git -C "$WORKDIR" commit -q -m "feat: implement story 50"
  cat <<'EOF'
{"type":"assistant.message","data":{"content":"<!-- fabrica:output:start -->\n```json\n{\"schema_version\":1,\"stage\":\"implementation\",\"summary\":\"Done\",\"status\":\"completed\",\"commit_summary\":\"feat: implement story 50\",\"pr_title\":\"feat: implement story 50\",\"pr_summary_bullets\":[\"Add feature\"],\"tests_run\":[],\"blocking_reason\":null}\n```\n<!-- fabrica:output:end -->"}}
EOF
elif grep -q 'stage (`review`)' "$PROMPT_FILE"; then
  COUNT=0
  if [ -f "__COUNTER__" ]; then COUNT=$(cat "__COUNTER__"); fi
  COUNT=$((COUNT + 1))
  printf '%s' "$COUNT" > "__COUNTER__"
  cat <<'EOF'
{"type":"assistant.message","data":{"content":"<!-- fabrica:output:start -->\n```json\n{\"schema_version\":1,\"stage\":\"review\",\"summary\":\"LGTM\",\"verdict\":\"approve\",\"review_body\":\"Approved.\",\"findings\":[]}\n```\n<!-- fabrica:output:end -->"}}
EOF
elif grep -q 'stage (`feedback`)' "$PROMPT_FILE"; then
  CURRENT=$(sed -n '/^<untrusted_review_threads>$/,/^<\/untrusted_review_threads>$/p' "$PROMPT_FILE")
  HISTORY=$(sed -n '/^<untrusted_prior_review_history>$/,/^<\/untrusted_prior_review_history>$/p' "$PROMPT_FILE")
  if printf '%s\n' "$CURRENT" | grep -Eq 'review:50[12]'; then
    echo "ERROR: superseded CHANGES_REQUESTED reviews leaked into actionable feedback" >&2
    exit 98
  fi
  printf '%s\n' "$CURRENT" | grep -q 'review:503'
  printf '%s\n' "$HISTORY" | grep -q 'review:501'
  printf '%s\n' "$HISTORY" | grep -q 'review:502'
  # Make zero commits: feedback was already addressed in current HEAD.
  cat <<'EOF'
{"type":"assistant.message","data":{"content":"<!-- fabrica:output:start -->\n```json\n{\"schema_version\":1,\"stage\":\"feedback\",\"summary\":\"Already addressed in current HEAD.\",\"status\":\"addressed\",\"dispositions\":[{\"thread_id\":\"review:503\",\"action\":\"implemented\",\"rationale\":\"Already fixed in HEAD.\",\"commit_sha\":null}],\"commits_created\":false,\"blocking_reason\":null}\n```\n<!-- fabrica:output:end -->"}}
EOF
else
  echo "ERROR: unexpected stage invocation" >&2
  exit 97
fi
"#
        .replace("__COUNTER__", &review_counter_file.display().to_string()),
    );

    let mut issues = HashMap::new();
    issues.insert(
        50,
        (
            "Avoid Stage 4/5a ping-pong on human review".to_string(),
            "## Subsystems\n\n`agent`\n".to_string(),
            vec![],
            vec![],
        ),
    );
    let gh_state = Arc::new(Mutex::new(SharedGitHubState {
        origin_dir: origin.clone(),
        backlog_body: "| # | Work item | Subsystems | Owner | Outcome | Prerequisite |\n|---|---|---|---|---|---|\n| 50 | #50 Avoid Stage 4/5a ping-pong on human review | `agent` | | Ready | None |\n".to_string(),
        lock_ref_sha: None,
        lock_commits: HashMap::new(),
        issues,
        closed_issues: HashSet::new(),
        timelines: HashMap::new(),
        prs: vec![],
        merged_prs: vec![],
        deleted_remote_branches: vec![],
        created_issues: vec![],
        next_issue_number: 600,
        reviews: HashMap::new(),
        threads: HashMap::new(),
        thread_replies: vec![],
        resolved_threads: vec![],
        comments: HashMap::new(),
        check_runs_by_sha: HashMap::new(),
        statuses_by_sha: HashMap::new(),
        submitted_review_payloads: vec![],
        tokens_seen: vec![],
    }));

    let (_tx, rx) = watch::channel(false);
    let author_logs = SharedBuffer::default();
    let mut author = build_agent_runner(
        "agent-adam",
        "gho_synthetic_author_token_91111",
        &clone_author,
        &wt_tmp.path().join("wt-author"),
        &copilot_script,
        gh_state.clone(),
        author_logs.clone(),
        rx.clone(),
    );
    let mut peer = build_agent_runner(
        "agent-betty",
        "gho_synthetic_peer_token_92222",
        &clone_peer,
        &wt_tmp.path().join("wt-peer"),
        &copilot_script,
        gh_state.clone(),
        SharedBuffer::default(),
        rx,
    );

    // 1. Author opens PR #100 on head_sha.
    let branch = match author.run_once().await.unwrap() {
        CycleOutcome::PrOpened {
            pr_number: 100,
            branch,
            ..
        } => branch,
        other => panic!("expected PrOpened(#100), got {other:?}"),
    };
    let head_sha = run_git_bare(&origin, &["rev-parse", &format!("refs/heads/{branch}")]);
    let older_sha = "1".repeat(40);
    {
        let mut st = gh_state.lock().unwrap();
        st.check_runs_by_sha.insert(
            head_sha,
            vec![json!({
                "id": 1,
                "name": "CI",
                "status": "completed",
                "conclusion": "success",
                "started_at": "2026-12-10T21:00:00Z",
                "completed_at": "2026-12-10T21:01:00Z"
            })],
        );
        // Seed historical superseded reviews plus one active human CHANGES_REQUESTED review (503).
        st.reviews.insert(
            100,
            vec![
                json!({
                    "id": 501,
                    "user": { "login": "agent-betty", "type": "User" },
                    "author_association": "MEMBER",
                    "state": "CHANGES_REQUESTED",
                    "commit_id": older_sha,
                    "body": "Superseded peer review",
                    "submitted_at": "2026-12-10T20:00:00Z"
                }),
                json!({
                    "id": 502,
                    "user": { "login": "maintainer-alice", "type": "User" },
                    "author_association": "OWNER",
                    "state": "CHANGES_REQUESTED",
                    "commit_id": older_sha,
                    "body": "Superseded human review",
                    "submitted_at": "2026-12-10T20:10:00Z"
                }),
                json!({
                    "id": 503,
                    "user": { "login": "maintainer-alice", "type": "User" },
                    "author_association": "OWNER",
                    "state": "CHANGES_REQUESTED",
                    "commit_id": older_sha,
                    "body": "Active human review",
                    "submitted_at": "2026-12-10T20:20:00Z"
                }),
            ],
        );
    }

    // 2. Peer reviews PR #100 on head_sha, approves (superseding review:501), and removes needs-review.
    assert_eq!(
        peer.run_once().await.unwrap(),
        CycleOutcome::PeerReviewSubmitted {
            pr_number: 100,
            verdict: ReviewVerdict::Approve,
            needs_review_removed: true,
        }
    );

    // 3. Author enters Stage 5a, addresses only active review:503, makes zero commits, and escalates
    // cleanly to needs-human without re-applying needs-review.
    assert_eq!(
        author.run_once().await.unwrap(),
        CycleOutcome::Escalated {
            issue_number: 50,
            reason_code: "changes_requested_awaiting_reviewer".to_string(),
        }
    );

    // 4. Peer runs again and stays Idle — no duplicate Stage 4 review on the unchanged head_sha!
    assert_eq!(peer.run_once().await.unwrap(), CycleOutcome::Idle);
    assert_eq!(
        std::fs::read_to_string(&review_counter_file)
            .unwrap()
            .trim(),
        "1",
        "peer must not re-review unchanged head_sha"
    );

    let st = gh_state.lock().unwrap();
    let pr = st.prs.iter().find(|p| p.number == 100).unwrap();
    assert!(!pr.labels.iter().any(|l| l == LABEL_NEEDS_REVIEW));
    assert!(pr.labels.iter().any(|l| l == LABEL_NEEDS_HUMAN));
}

#[tokio::test]
async fn stage5a_metadata_only_pr_title_and_summary_update_converges_without_human_escalation() {
    let (_repo_tmp, origin, clone_author, clone_peer) = seed_origin_and_two_clones();
    let wt_tmp = tempdir().unwrap();
    let bin_tmp = tempdir().unwrap();

    let review_counter_file = bin_tmp.path().join("meta_review_count");
    let copilot_script = write_exec_script(
        bin_tmp.path(),
        "fake-copilot-pr-metadata-update",
        &r#"#!/bin/sh
set -eu
WORKDIR="$PWD"
USAGE_FILE=""
PROMPT_ARG=""
while [ $# -gt 0 ]; do
  case "$1" in
    -C) WORKDIR="$2"; shift 2 ;;
    --usage-output-file) USAGE_FILE="$2"; shift 2 ;;
    -p) PROMPT_ARG="$2"; shift 2 ;;
    *) shift 1 ;;
  esac
done
printf '{"input_tokens":80,"output_tokens":30,"ai_credits":0.1}\n' > "$USAGE_FILE"
PROMPT_FILE=$(printf '%s' "$PROMPT_ARG" | sed 's/.* in //; s/\.$//')

if grep -q 'stage (`readiness`)' "$PROMPT_FILE"; then
  cat <<'EOF'
{"type":"assistant.message","data":{"content":"<!-- fabrica:output:start -->\n```json\n{\"schema_version\":1,\"stage\":\"readiness\",\"summary\":\"Ready\",\"verdict\":\"ready\",\"questions\":[],\"resolution_evidence\":[],\"complexity_rationale\":null,\"suggested_subtasks\":[],\"acceptance_criteria_checked\":[\"Feature\"],\"assumptions\":[]}\n```\n<!-- fabrica:output:end -->"}}
EOF
elif grep -q 'stage (`implementation`)' "$PROMPT_FILE"; then
  printf 'pub fn base() -> i32 { 1 }\npub fn feature() -> i32 { 42 }\n' > "$WORKDIR/src/lib.rs"
  git -C "$WORKDIR" add src/lib.rs
  git -C "$WORKDIR" commit -q -m "feat: add ADR 0014 visual review"
  cat <<'EOF'
{"type":"assistant.message","data":{"content":"<!-- fabrica:output:start -->\n```json\n{\"schema_version\":1,\"stage\":\"implementation\",\"summary\":\"Initial summary mentioning checks.gates[].\",\"status\":\"completed\",\"commit_summary\":\"feat: add ADR 0014 visual review\",\"pr_title\":\"feat(adr): add ADR 0012 visual review\",\"pr_summary_bullets\":[\"Add checks.gates[] and visual review\"],\"tests_run\":[],\"blocking_reason\":null}\n```\n<!-- fabrica:output:end -->"}}
EOF
elif grep -q 'stage (`review`)' "$PROMPT_FILE"; then
  COUNT=0
  if [ -f "__COUNTER__" ]; then COUNT=$(cat "__COUNTER__"); fi
  COUNT=$((COUNT + 1))
  printf '%s' "$COUNT" > "__COUNTER__"
  if [ "$COUNT" -eq 1 ]; then
    cat <<'EOF'
{"type":"assistant.message","data":{"content":"<!-- fabrica:output:start -->\n```json\n{\"schema_version\":1,\"stage\":\"review\",\"summary\":\"Update PR title and summary.\",\"verdict\":\"request_changes\",\"review_body\":\"Please update PR title from ADR 0012 to ADR 0014 and trim checks.gates[] from summary.\",\"findings\":[{\"severity\":\"blocking\",\"path\":\"src/lib.rs\",\"line\":2,\"side\":\"RIGHT\",\"comment\":\"Update PR title to ADR 0014 and refresh PR summary bullets.\"}]}\n```\n<!-- fabrica:output:end -->"}}
EOF
  else
    # Verify Stage 4 round 2 sees the refreshed PR title and summary while validation remains intact.
    grep -q 'feat(adr): add ADR 0014 visual review' "$PROMPT_FILE"
    grep -q 'Add ADR 0014 read-only visual review spec' "$PROMPT_FILE"
    grep -q '## Validation' "$PROMPT_FILE"
    if sed -n '/<untrusted_pr_title>/,/<\/untrusted_pr_body>/p' "$PROMPT_FILE" | grep -q 'ADR 0012'; then
      echo "ERROR: stale ADR 0012 title remained in PR metadata" >&2
      exit 96
    fi
    grep -q 'review:1' "$PROMPT_FILE"
    cat <<'EOF'
{"type":"assistant.message","data":{"content":"<!-- fabrica:output:start -->\n```json\n{\"schema_version\":1,\"stage\":\"review\",\"summary\":\"LGTM\",\"verdict\":\"approve\",\"review_body\":\"PR title and description now match ADR 0014.\",\"findings\":[]}\n```\n<!-- fabrica:output:end -->"}}
EOF
  fi
elif grep -q 'stage (`feedback`)' "$PROMPT_FILE"; then
  # Metadata-only Stage 5a update: zero new Git commits.
  cat <<'EOF'
{"type":"assistant.message","data":{"content":"<!-- fabrica:output:start -->\n```json\n{\"schema_version\":1,\"stage\":\"feedback\",\"summary\":\"Updated PR title to ADR 0014 and refreshed summary bullets.\",\"status\":\"addressed\",\"dispositions\":[{\"thread_id\":\"PRRT_1_0\",\"action\":\"implemented\",\"rationale\":\"Updated PR title and summary via outer runner.\",\"commit_sha\":null},{\"thread_id\":\"review:1\",\"action\":\"implemented\",\"rationale\":\"Updated PR title and summary per review body.\",\"commit_sha\":null}],\"commits_created\":false,\"pr_title\":\"feat(adr): add ADR 0014 visual review\",\"pr_summary_bullets\":[\"Add ADR 0014 read-only visual review spec\",\"Defer checks.gates[] to a follow-up ADR\"],\"blocking_reason\":null}\n```\n<!-- fabrica:output:end -->"}}
EOF
elif grep -q 'stage (`followup`)' "$PROMPT_FILE"; then
  cat <<'EOF'
{"type":"assistant.message","data":{"content":"<!-- fabrica:output:start -->\n```json\n{\"schema_version\":1,\"stage\":\"followup\",\"summary\":\"No follow-ups.\",\"proposals\":[]}\n```\n<!-- fabrica:output:end -->"}}
EOF
else
  echo "ERROR: unexpected stage invocation" >&2
  exit 97
fi
"#
        .replace("__COUNTER__", &review_counter_file.display().to_string()),
    );

    let mut issues = HashMap::new();
    issues.insert(
        51,
        (
            "Support Stage 5a PR metadata updates".to_string(),
            "## Subsystems\n\n`agent`\n".to_string(),
            vec![],
            vec![],
        ),
    );
    let gh_state = Arc::new(Mutex::new(SharedGitHubState {
        origin_dir: origin.clone(),
        backlog_body: "| # | Work item | Subsystems | Owner | Outcome | Prerequisite |\n|---|---|---|---|---|---|\n| 51 | #51 Support Stage 5a PR metadata updates | `agent` | | Ready | None |\n".to_string(),
        lock_ref_sha: None,
        lock_commits: HashMap::new(),
        issues,
        closed_issues: HashSet::new(),
        timelines: HashMap::new(),
        prs: vec![],
        merged_prs: vec![],
        deleted_remote_branches: vec![],
        created_issues: vec![],
        next_issue_number: 600,
        reviews: HashMap::new(),
        threads: HashMap::new(),
        thread_replies: vec![],
        resolved_threads: vec![],
        comments: HashMap::new(),
        check_runs_by_sha: HashMap::new(),
        statuses_by_sha: HashMap::new(),
        submitted_review_payloads: vec![],
        tokens_seen: vec![],
    }));

    let (_tx, rx) = watch::channel(false);
    let author_logs = SharedBuffer::default();
    let mut author = build_agent_runner(
        "agent-adam",
        "gho_synthetic_author_token_93333",
        &clone_author,
        &wt_tmp.path().join("wt-author"),
        &copilot_script,
        gh_state.clone(),
        author_logs.clone(),
        rx.clone(),
    );
    let mut peer = build_agent_runner(
        "agent-betty",
        "gho_synthetic_peer_token_94444",
        &clone_peer,
        &wt_tmp.path().join("wt-peer"),
        &copilot_script,
        gh_state.clone(),
        SharedBuffer::default(),
        rx,
    );

    // 1. Author opens PR #100 with initial ADR 0012 title and stale summary.
    let branch = match author.run_once().await.unwrap() {
        CycleOutcome::PrOpened {
            pr_number: 100,
            branch,
            ..
        } => branch,
        other => panic!("expected PrOpened(#100), got {other:?}"),
    };
    let head_sha = run_git_bare(&origin, &["rev-parse", &format!("refs/heads/{branch}")]);
    {
        let mut st = gh_state.lock().unwrap();
        st.check_runs_by_sha.insert(
            head_sha.clone(),
            vec![json!({
                "id": 1,
                "name": "CI",
                "status": "completed",
                "conclusion": "success",
                "started_at": "2026-12-13T21:00:00Z",
                "completed_at": "2026-12-13T21:01:00Z"
            })],
        );
    }

    // 2. Peer requests changes on PR title & description.
    assert_eq!(
        peer.run_once().await.unwrap(),
        CycleOutcome::PeerReviewSubmitted {
            pr_number: 100,
            verdict: ReviewVerdict::RequestChanges,
            needs_review_removed: true,
        }
    );

    // 3. Author runs Stage 5a with zero new commits, updates PR title & summary via outer runner,
    //    posts itemized dispositions, and returns PrAwaitingReview (no needs-human escalation).
    assert_eq!(
        author.run_once().await.unwrap(),
        CycleOutcome::PrAwaitingReview {
            issue_number: 51,
            pr_number: 100,
            head_sha: head_sha.clone(),
        }
    );

    {
        let st = gh_state.lock().unwrap();
        let pr = st.prs.iter().find(|p| p.number == 100).unwrap();
        assert_eq!(pr.title, "feat(adr): add ADR 0014 visual review");
        assert!(
            pr.body
                .contains("- Add ADR 0014 read-only visual review spec")
        );
        assert!(
            pr.body
                .contains("- Defer checks.gates[] to a follow-up ADR")
        );
        assert!(!pr.body.contains("Initial summary mentioning"));
        assert!(pr.body.contains("## Validation"));
        assert!(pr.body.contains("Closes #51"));
        assert!(pr.body.contains("<!-- fabrica:trace "));
        assert!(!pr.labels.iter().any(|l| l == LABEL_NEEDS_HUMAN));
        assert!(pr.labels.iter().any(|l| l == LABEL_NEEDS_REVIEW));
        assert_eq!(st.resolved_threads, vec!["PRRT_1_0".to_string()]);
    }

    // 4. Peer re-reviews PR #100 on the same head_sha, verifies updated title & summary, approves.
    assert_eq!(
        peer.run_once().await.unwrap(),
        CycleOutcome::PeerReviewSubmitted {
            pr_number: 100,
            verdict: ReviewVerdict::Approve,
            needs_review_removed: true,
        }
    );

    // 5. Author merges PR #100 and completes Stage 7 cleanly.
    assert!(matches!(
        author.run_once().await.unwrap(),
        CycleOutcome::PrMergedAndCompleted {
            issue_number: 51,
            pr_number: 100,
            ..
        }
    ));
    let expected_trace = compute_issue_trace_id("example-org/example-repo", 51);
    let st = gh_state.lock().unwrap();
    let pr = st.prs.iter().find(|p| p.number == 100).unwrap();
    assert!(pr.body.contains(&format!("trace_id={expected_trace}")));
    assert!(st.merged_prs.iter().any(|(num, _, _)| *num == 100));
}

#[tokio::test]
async fn stage5c_skips_eager_sync_when_reserved_path_pr_has_sha_pinned_human_approval() {
    let (repo_tmp, origin, clone_author, clone_peer) = seed_origin_and_two_clones();
    let wt_tmp = tempdir().unwrap();
    let bin_tmp = tempdir().unwrap();

    let copilot_script = write_exec_script(
        bin_tmp.path(),
        "fake-copilot-human-approved-skip-sync",
        r#"#!/bin/sh
set -e
WORKDIR=""
USAGE_FILE=""
PROMPT_ARG=""
while [ $# -gt 0 ]; do
  case "$1" in
    -C) WORKDIR="$2"; shift 2 ;;
    --usage-output-file) USAGE_FILE="$2"; shift 2 ;;
    -p) PROMPT_ARG="$2"; shift 2 ;;
    *) shift 1 ;;
  esac
done
printf '{"input_tokens":80,"output_tokens":30,"ai_credits":0.1}\n' > "$USAGE_FILE"
PROMPT_FILE=$(printf '%s' "$PROMPT_ARG" | sed 's/.* in //; s/\.$//')

if grep -q 'stage (`readiness`)' "$PROMPT_FILE"; then
  cat <<'EOF'
{"type":"assistant.message","data":{"content":"<!-- fabrica:output:start -->\n```json\n{\"schema_version\":1,\"stage\":\"readiness\",\"summary\":\"Ready\",\"verdict\":\"ready\",\"questions\":[],\"resolution_evidence\":[],\"complexity_rationale\":null,\"suggested_subtasks\":[],\"acceptance_criteria_checked\":[\"Config\"],\"assumptions\":[]}\n```\n<!-- fabrica:output:end -->"}}
EOF
elif grep -q 'stage (`implementation`)' "$PROMPT_FILE"; then
  printf 'pub fn base() -> i32 { 1 }\npub fn feature() -> i32 { 99 }\n' > "$WORKDIR/src/lib.rs"
  printf '\n# reserved change\n' >> "$WORKDIR/.fabrica/config.yml"
  git -C "$WORKDIR" add src/lib.rs .fabrica/config.yml
  git -C "$WORKDIR" commit -q -m "chore(config): update fabrica config"
  cat <<'EOF'
{"type":"assistant.message","data":{"content":"<!-- fabrica:output:start -->\n```json\n{\"schema_version\":1,\"stage\":\"implementation\",\"summary\":\"Updated config\",\"status\":\"completed\",\"commit_summary\":\"chore(config): update fabrica config\",\"pr_title\":\"chore(config): update fabrica config\",\"pr_summary_bullets\":[\"Update .fabrica/config.yml\"],\"tests_run\":[],\"blocking_reason\":null}\n```\n<!-- fabrica:output:end -->"}}
EOF
elif grep -q 'stage (`review`)' "$PROMPT_FILE"; then
  cat <<'EOF'
{"type":"assistant.message","data":{"content":"<!-- fabrica:output:start -->\n```json\n{\"schema_version\":1,\"stage\":\"review\",\"summary\":\"LGTM\",\"verdict\":\"approve\",\"review_body\":\"Looks good for human merge gate.\",\"findings\":[]}\n```\n<!-- fabrica:output:end -->"}}
EOF
elif grep -q 'stage (`followup`)' "$PROMPT_FILE"; then
  cat <<'EOF'
{"type":"assistant.message","data":{"content":"<!-- fabrica:output:start -->\n```json\n{\"schema_version\":1,\"stage\":\"followup\",\"summary\":\"No follow-ups needed.\",\"proposals\":[]}\n```\n<!-- fabrica:output:end -->"}}
EOF
else
  exit 1
fi
"#,
    );

    let mut issues = HashMap::new();
    issues.insert(
        60,
        (
            "Update reserved config".to_string(),
            "## Subsystems\n\n`config`\n".to_string(),
            vec![],
            vec![],
        ),
    );
    let gh_state = Arc::new(Mutex::new(SharedGitHubState {
        origin_dir: origin.clone(),
        backlog_body: "| # | Work item | Subsystems | Owner | Outcome | Prerequisite |\n|---|---|---|---|---|---|\n| 60 | #60 Update reserved config | `config` | | Ready | None |\n".to_string(),
        lock_ref_sha: None,
        lock_commits: HashMap::new(),
        issues,
        closed_issues: HashSet::new(),
        timelines: HashMap::new(),
        prs: vec![],
        merged_prs: vec![],
        deleted_remote_branches: vec![],
        created_issues: vec![],
        next_issue_number: 300,
        reviews: HashMap::new(),
        threads: HashMap::new(),
        thread_replies: vec![],
        resolved_threads: vec![],
        comments: HashMap::new(),
        check_runs_by_sha: HashMap::new(),
        statuses_by_sha: HashMap::new(),
        submitted_review_payloads: vec![],
        tokens_seen: vec![],
    }));

    let (_tx, rx) = watch::channel(false);
    let author_logs = SharedBuffer::default();
    let peer_logs = SharedBuffer::default();
    let mut author = build_agent_runner(
        "agent-adam",
        "gho_synthetic_author_token_77777",
        &clone_author,
        &wt_tmp.path().join("wt-author"),
        &copilot_script,
        gh_state.clone(),
        author_logs.clone(),
        rx.clone(),
    );
    let mut peer = build_agent_runner(
        "agent-betty",
        "gho_synthetic_peer_token_88888",
        &clone_peer,
        &wt_tmp.path().join("wt-peer"),
        &copilot_script,
        gh_state.clone(),
        peer_logs,
        rx,
    );

    // 1. Author opens PR #100 touching `.fabrica/config.yml`
    let branch = match author.run_once().await.unwrap() {
        CycleOutcome::PrOpened {
            issue_number: 60,
            pr_number: 100,
            branch,
            ..
        } => branch,
        other => panic!("expected PrOpened, got {other:?}"),
    };
    let head_sha = run_git_bare(&origin, &["rev-parse", &format!("refs/heads/{branch}")]);
    gh_state.lock().unwrap().check_runs_by_sha.insert(
        head_sha.clone(),
        vec![json!({
            "id": 1,
            "name": "CI",
            "status": "completed",
            "conclusion": "success",
            "started_at": "2026-12-14T10:00:00Z",
            "completed_at": "2026-12-14T10:01:00Z"
        })],
    );

    // 2. Peer approves PR #100
    assert_eq!(
        peer.run_once().await.unwrap(),
        CycleOutcome::PeerReviewSubmitted {
            pr_number: 100,
            verdict: ReviewVerdict::Approve,
            needs_review_removed: true,
        }
    );

    // 3. Author hands off PR #100 at Stage 6a human merge gate.
    assert!(matches!(
        author.run_once().await.unwrap(),
        CycleOutcome::HandedOffForHumanMerge {
            issue_number: 60,
            pr_number: 100,
            ..
        }
    ));

    // 4. Advance `origin/main` with an unrelated non-conflicting commit while waiting for human review.
    let advancer = repo_tmp.path().join("advancer-unrelated");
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
    std::fs::write(advancer.join("NOTES.md"), "# Unrelated PR merged to main\n").unwrap();
    run_git(&advancer, &["add", "NOTES.md"]);
    run_git(&advancer, &["commit", "-m", "docs: unrelated main merge"]);
    run_git(&advancer, &["push", "origin", "main"]);

    // 5. Maintainer approves exact `head_sha` and removes `needs-human` from PR #100 (Option 1).
    {
        let mut st = gh_state.lock().unwrap();
        st.reviews.entry(100).or_default().push(json!({
            "id": 99,
            "user": { "login": "maintainer-alice" },
            "author_association": "OWNER",
            "state": "APPROVED",
            "commit_id": head_sha,
            "body": "Approved for automated merge.",
            "submitted_at": "2026-12-14T10:05:00Z"
        }));
        if let Some(pr) = st.prs.iter_mut().find(|p| p.number == 100) {
            pr.labels.retain(|l| l != LABEL_NEEDS_HUMAN);
            pr.mergeable = Some(true);
            pr.mergeable_state = "clean".to_string();
        }
        if let Some((_, _, labels, _)) = st.issues.get_mut(&60) {
            labels.retain(|l| l != LABEL_NEEDS_HUMAN);
        }
    }

    // 6. Author resumes PR #100: despite `origin/main` advancing, Stage 5c skips eager ancestry
    // sync and merges `head_sha` directly in Stage 6b without invalidating the human's approval!
    let merged = author.run_once().await.unwrap();
    assert_eq!(
        merged,
        CycleOutcome::PrMergedAndCompleted {
            issue_number: 60,
            pr_number: 100,
            merge_commit_sha: head_sha.clone(),
            backlog_updated: true,
            followup_issues_filed: 0,
        }
    );

    let st = gh_state.lock().unwrap();
    assert_eq!(st.merged_prs.len(), 1);
    assert_eq!(st.merged_prs[0].0, 100);
    assert_eq!(st.merged_prs[0].2, head_sha);
    assert!(
        !st.comments
            .get(&100)
            .into_iter()
            .flatten()
            .any(|c| c["body"].as_str().unwrap_or("").contains("type=sync")),
        "must NOT push a sync commit or post a Stage 5c sync attempt marker"
    );
}
