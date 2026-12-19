use chrono::{DateTime, Utc};
use fabrica_agent::local_check::SystemLocalCheckRunner;
use fabrica_agent::runner::{CycleOutcome, IssueAgentRunner, RunnerContext, RunnerPorts};
use fabrica_agent::runtime::SystemAgentRuntime;
use fabrica_copilot::agent_adapter::CopilotStageRunner;
use fabrica_copilot::harness::CopilotStageHarness;
use fabrica_core::agent::{BacklogTarget, LABEL_NEEDS_REVIEW};
use fabrica_core::config::{
    CliOverrides, DecompositionMode, EnvOverrides, FabricaConfig, LogFormat, LogLevel,
};
use fabrica_core::copilot::NoReadOnlyCredentialProvider;
use fabrica_core::secret::SecretRedactor;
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
use std::time::{Duration, Instant};
use tempfile::tempdir;
use tokio::sync::watch;

#[path = "support/delivery.rs"]
mod delivery;
#[cfg(unix)]
#[path = "support/exec.rs"]
mod exec;
#[cfg(unix)]
#[path = "support/reconciliation.rs"]
mod reconciliation;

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

#[cfg(unix)]
fn seed_repo_with_local_check() -> (tempfile::TempDir, PathBuf, PathBuf) {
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

    std::fs::create_dir_all(seed.join(".fabrica")).unwrap();
    std::fs::create_dir_all(seed.join("docs/adrs")).unwrap();
    std::fs::write(
        seed.join(".fabrica/config.yml"),
        "version: 1\nchecks:\n  local_command: ./check.sh\n  local_timeout_seconds: 30\ncopilot:\n  sandbox: false\nlimits:\n  max_local_fix_attempts: 2\n",
    )
    .unwrap();
    std::fs::write(seed.join("AGENTS.md"), "Synthetic AGENTS instructions.\n").unwrap();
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
    write_exec_script(
        &seed,
        "check.sh",
        "#!/bin/sh\ntest -z \"${FABRICA_TELEMETRY_READ_TOKEN+x}\" || exit 2\ngrep -q 'MARKER_FIXED' feature.txt || { echo 'missing MARKER_FIXED in feature.txt' >&2; exit 1; }\necho 'check.sh passed'\n",
    );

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
    run_git(&clone, &["config", "user.name", "Synthetic Test Bot"]);
    run_git(&clone, &["config", "user.email", "bot@example.invalid"]);

    (root, origin, clone)
}

#[derive(Default)]
struct MockGitHubApiState {
    origin: PathBuf,
    pr_author: &'static str,
    pr_sha: String,
    backlog_body: String,
    backlog_edits: usize,
    issues: HashMap<u64, Value>,
    timelines: HashMap<u64, Vec<Value>>,
    comments: HashMap<u64, Vec<Value>>,
    lock_ref_sha: Option<String>,
    commits: HashMap<String, (String, DateTime<Utc>)>,
    next_commit_seq: u32,
    created_pr: Option<Value>,
    pr_labels: Vec<String>,
    posted_comments: Vec<(u64, String)>,
    #[cfg(unix)]
    rehearsal: Option<reconciliation::Draft>,
}

struct MockGitHubApiExecutor {
    state: Arc<Mutex<MockGitHubApiState>>,
}

impl MockGitHubApiExecutor {
    fn http(code: u16, reason: &str, body: &str) -> GhCommandOutput {
        let now_rfc2822 = Utc::now().format("%a, %d %b %Y %H:%M:%S GMT");
        GhCommandOutput {
            status_code: i32::from(code >= 400),
            stdout: format!(
                "HTTP/2.0 {code} {reason}\r\nDate: {now_rfc2822}\r\nX-RateLimit-Remaining: 4999\r\n\r\n{body}"
            ),
            stderr: String::new(),
        }
    }
}

impl GhExecutor for MockGitHubApiExecutor {
    fn exec(
        &self,
        args: &[String],
        _cwd: Option<&Path>,
        _env_overrides: &[(String, String)],
        _env_removals: &[String],
    ) -> impl std::future::Future<Output = Result<GhCommandOutput, GhError>> + Send {
        let method_idx = args.iter().position(|a| a == "--method").unwrap();
        let method = args[method_idx + 1].as_str();
        let endpoint = args[method_idx + 2].as_str();
        let input_json: Option<Value> = args.iter().position(|a| a == "--input").map(|i| {
            let raw = std::fs::read_to_string(&args[i + 1]).unwrap();
            serde_json::from_str(&raw).unwrap()
        });

        let mut guard = self.state.lock().unwrap();
        #[cfg(unix)]
        if let Some(draft) = &mut guard.rehearsal {
            return std::future::ready(draft.respond(method, endpoint, input_json.as_ref()));
        }
        let resp = match (method, endpoint) {
            ("GET", "/versions") => Self::http(200, "OK", r#"["2022-11-28"]"#),
            ("GET", ep) if ep.ends_with("/rules/branches/main?per_page=100") => {
                Self::http(200, "OK", &delivery::rules().to_string())
            }
            ("GET", ep) if ep.contains("/issues?state=open&assignee=") => {
                let assignee = ep
                    .split("assignee=")
                    .nth(1)
                    .unwrap()
                    .split('&')
                    .next()
                    .unwrap();
                let list: Vec<Value> = guard
                    .issues
                    .values()
                    .filter(|i| {
                        i["state"] == "open"
                            && i["assignees"]
                                .as_array()
                                .is_some_and(|arr| arr.iter().any(|u| u["login"] == assignee))
                    })
                    .cloned()
                    .collect();
                Self::http(200, "OK", &serde_json::to_string(&list).unwrap())
            }
            ("GET", ep) if ep.ends_with("/pulls?state=open&per_page=100") => {
                Self::http(200, "OK", "[]")
            }
            ("GET", ep) if ep.contains("/issues?state=open&labels=needs-clarification") => {
                Self::http(200, "OK", "[]")
            }
            ("GET", ep) if ep.ends_with("/issues/1") => {
                let body = json!({
                    "number": 1,
                    "title": "Backlog",
                    "body": guard.backlog_body,
                    "state": "open",
                    "user": {"login": "maintainer-alice", "type": "User"},
                    "labels": [{"name": "fabrica:backlog"}],
                    "assignees": []
                });
                Self::http(200, "OK", &body.to_string())
            }
            ("PATCH", ep) if ep.ends_with("/issues/1") => {
                guard.backlog_edits += 1;
                let new_body = input_json.unwrap()["body"].as_str().unwrap().to_string();
                guard.backlog_body = new_body;
                Self::http(200, "OK", r#"{"number":1}"#)
            }
            ("GET", ep) if ep.contains("/issues/") && ep.contains("/timeline") => {
                let num: u64 = ep
                    .split("/issues/")
                    .nth(1)
                    .unwrap()
                    .split('/')
                    .next()
                    .unwrap()
                    .parse()
                    .unwrap();
                let events = guard.timelines.get(&num).cloned().unwrap_or_default();
                Self::http(200, "OK", &serde_json::to_string(&events).unwrap())
            }
            ("GET", ep) if ep.contains("/issues/") && ep.contains("/comments") => {
                let num: u64 = ep
                    .split("/issues/")
                    .nth(1)
                    .unwrap()
                    .split('/')
                    .next()
                    .unwrap()
                    .parse()
                    .unwrap();
                let comments = guard.comments.get(&num).cloned().unwrap_or_default();
                Self::http(200, "OK", &serde_json::to_string(&comments).unwrap())
            }
            ("POST", ep) if ep.contains("/issues/") && ep.ends_with("/comments") => {
                let num: u64 = ep
                    .split("/issues/")
                    .nth(1)
                    .unwrap()
                    .split('/')
                    .next()
                    .unwrap()
                    .parse()
                    .unwrap();
                let body = input_json.unwrap()["body"].as_str().unwrap().to_string();
                guard.posted_comments.push((num, body));
                Self::http(201, "Created", r#"{"id":1}"#)
            }
            ("POST", ep) if ep.contains("/issues/") && ep.ends_with("/assignees") => {
                let num: u64 = ep
                    .split("/issues/")
                    .nth(1)
                    .unwrap()
                    .split('/')
                    .next()
                    .unwrap()
                    .parse()
                    .unwrap();
                let assignees = input_json.unwrap()["assignees"].as_array().unwrap().clone();
                if let Some(issue) = guard.issues.get_mut(&num) {
                    let arr = issue["assignees"].as_array_mut().unwrap();
                    for a in &assignees {
                        let login = a.as_str().unwrap();
                        if !arr.iter().any(|u| u["login"] == login) {
                            arr.push(json!({"login": login, "type": "User"}));
                        }
                    }
                }
                let tl = guard.timelines.entry(num).or_default();
                for a in &assignees {
                    let login = a.as_str().unwrap();
                    tl.push(json!({
                        "event": "assigned",
                        "assignee": {"login": login, "type": "User"},
                        "created_at": Utc::now().to_rfc3339()
                    }));
                }
                Self::http(201, "Created", "{}")
            }
            ("DELETE", ep) if ep.contains("/issues/") && ep.ends_with("/assignees") => {
                let num: u64 = ep
                    .split("/issues/")
                    .nth(1)
                    .unwrap()
                    .split('/')
                    .next()
                    .unwrap()
                    .parse()
                    .unwrap();
                let assignees = input_json.unwrap()["assignees"].as_array().unwrap().clone();
                if let Some(issue) = guard.issues.get_mut(&num) {
                    let arr = issue["assignees"].as_array_mut().unwrap();
                    arr.retain(|u| !assignees.iter().any(|r| r.as_str() == u["login"].as_str()));
                }
                Self::http(200, "OK", "{}")
            }
            ("POST", ep) if ep.contains("/issues/") && ep.ends_with("/labels") => {
                let num: u64 = ep
                    .split("/issues/")
                    .nth(1)
                    .unwrap()
                    .split('/')
                    .next()
                    .unwrap()
                    .parse()
                    .unwrap();
                let labels: Vec<String> = input_json.unwrap()["labels"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|v| v.as_str().unwrap().to_string())
                    .collect();
                if num == 42 {
                    guard.pr_labels.extend(labels);
                } else if let Some(issue) = guard.issues.get_mut(&num) {
                    let arr = issue["labels"].as_array_mut().unwrap();
                    for l in labels {
                        arr.push(json!({"name": l}));
                    }
                }
                Self::http(200, "OK", "[]")
            }
            ("GET", ep) if ep.contains("/issues/") => {
                let num: u64 = ep
                    .split("/issues/")
                    .nth(1)
                    .unwrap()
                    .split('?')
                    .next()
                    .unwrap()
                    .parse()
                    .unwrap();
                match guard.issues.get(&num) {
                    Some(v) => Self::http(200, "OK", &v.to_string()),
                    None => Self::http(404, "Not Found", r#"{"message":"Not Found"}"#),
                }
            }
            ("GET", ep) if ep.contains("/commits/main") => Self::http(
                200,
                "OK",
                &json!({"commit": {"tree": {"sha": "1".repeat(40)}}}).to_string(),
            ),
            ("POST", ep) if ep.ends_with("/git/commits") => {
                guard.next_commit_seq += 1;
                let sha = format!("{:040x}", guard.next_commit_seq);
                let msg = input_json.unwrap()["message"].as_str().unwrap().to_string();
                let now = Utc::now();
                guard.commits.insert(sha.clone(), (msg.clone(), now));
                Self::http(
                    201,
                    "Created",
                    &json!({
                        "sha": sha,
                        "message": msg,
                        "committer": {"date": now.to_rfc3339()}
                    })
                    .to_string(),
                )
            }
            ("POST", ep) if ep.ends_with("/git/refs") => {
                let sha = input_json.unwrap()["sha"].as_str().unwrap().to_string();
                if guard.lock_ref_sha.is_some() {
                    Self::http(
                        422,
                        "Unprocessable Entity",
                        r#"{"message":"Reference already exists"}"#,
                    )
                } else {
                    guard.lock_ref_sha = Some(sha);
                    Self::http(201, "Created", "{}")
                }
            }
            ("GET", ep) if ep.contains("/git/ref/fabrica/locks/backlog") => {
                match &guard.lock_ref_sha {
                    Some(sha) => {
                        Self::http(200, "OK", &json!({"object": {"sha": sha}}).to_string())
                    }
                    None => Self::http(404, "Not Found", r#"{"message":"Not Found"}"#),
                }
            }
            ("GET", ep) if ep.contains("/git/commits/") => {
                let sha = ep.split("/git/commits/").nth(1).unwrap();
                match guard.commits.get(sha) {
                    Some((msg, dt)) => Self::http(
                        200,
                        "OK",
                        &json!({
                            "sha": sha,
                            "message": msg,
                            "committer": {"date": dt.to_rfc3339()}
                        })
                        .to_string(),
                    ),
                    None => Self::http(404, "Not Found", r#"{"message":"Not Found"}"#),
                }
            }
            ("DELETE", ep) if ep.contains("/git/refs/fabrica/locks/backlog") => {
                guard.lock_ref_sha = None;
                Self::http(204, "No Content", "")
            }
            ("POST", "/graphql") => {
                let query = input_json
                    .as_ref()
                    .and_then(|p| p["query"].as_str())
                    .unwrap_or("");
                if query.contains("DeliveryPage") {
                    return std::future::ready(Ok(Self::http(
                        200,
                        "OK",
                        &delivery::empty_pending().to_string(),
                    )));
                }
                if query.contains("DeliveryCapabilities") {
                    return std::future::ready(Ok(Self::http(
                        200,
                        "OK",
                        &delivery::target("main").to_string(),
                    )));
                }
                if query.contains("parent { number") {
                    let resp = json!({"data":{"repository":{"issue":{"parent":null}}}});
                    return std::future::ready(Ok(Self::http(200, "OK", &resp.to_string())));
                }
                if query.contains("headRefOid reviewDecision") {
                    let resp = json!({"data": {"repository": {"pullRequest": {
                        "headRefOid": guard.pr_sha,
                        "reviewDecision": null
                    }}}});
                    return std::future::ready(Ok(Self::http(200, "OK", &resp.to_string())));
                }
                if query.contains("owner { __typename }") && query.contains("blockedBy") {
                    let resp = json!({
                        "data": {
                            "repository": {
                                "owner": { "__typename": "Organization" },
                                "issues": {
                                    "nodes": [{ "blockedBy": { "totalCount": 0 } }]
                                }
                            }
                        }
                    });
                    return std::future::ready(Ok(Self::http(200, "OK", &resp.to_string())));
                }
                let mut repo_obj = serde_json::Map::new();
                for token in query.split_whitespace() {
                    if let Some(alias) = token.strip_suffix(':')
                        && let Some(num_str) = alias.strip_prefix('i')
                        && let Ok(num) = num_str.parse::<u64>()
                    {
                        let node = if let Some(issue) = guard.issues.get(&num) {
                            if issue.get("pull_request").is_some() {
                                json!({ "__typename": "PullRequest" })
                            } else {
                                let state = issue["state"]
                                    .as_str()
                                    .unwrap_or("open")
                                    .to_ascii_uppercase();
                                let state_reason = issue
                                    .get("state_reason")
                                    .and_then(Value::as_str)
                                    .map(str::to_ascii_uppercase);
                                let mut issue_obj = json!({
                                    "__typename": "Issue",
                                    "state": state,
                                    "stateReason": state_reason,
                                });
                                if query.contains("blockedBy") {
                                    issue_obj["blockedBy"] = json!({
                                        "totalCount": 0,
                                        "pageInfo": { "hasNextPage": false, "endCursor": null },
                                        "nodes": []
                                    });
                                }
                                issue_obj
                            }
                        } else {
                            Value::Null
                        };
                        repo_obj.insert(alias.to_string(), node);
                    }
                }
                Self::http(
                    200,
                    "OK",
                    &json!({ "data": { "repository": repo_obj } }).to_string(),
                )
            }
            ("POST", ep) if ep.ends_with("/pulls") => {
                let payload = input_json.unwrap();
                guard.pr_sha = run_git(
                    &guard.origin,
                    &[
                        "--git-dir=.",
                        "rev-parse",
                        payload["head"].as_str().unwrap(),
                    ],
                );
                guard.created_pr = Some(payload.clone());
                let resp = json!({
                    "number": 42,
                    "draft": payload["draft"],
                    "html_url": "https://github.com/example-org/example-repo/pull/42",
                    "head": {"ref": payload["head"], "sha": guard.pr_sha}
                });
                Self::http(201, "Created", &resp.to_string())
            }
            ("GET", ep) if ep.ends_with("/pulls/42") => {
                let payload = guard.created_pr.as_ref().unwrap();
                let resp = json!({
                    "number": 42, "state": "open", "title": payload["title"], "body": payload["body"],
                    "draft": payload["draft"],
                    "user": {"login": guard.pr_author},
                    "head": {"ref": payload["head"], "sha": guard.pr_sha},
                    "base": {"ref": payload["base"], "sha": run_git(&guard.origin, &["--git-dir=.", "rev-parse", "main"])},
                    "mergeable": true, "mergeable_state": "clean"
                });
                Self::http(200, "OK", &resp.to_string())
            }
            other => panic!("unexpected mock gh request: {other:?}"),
        };

        std::future::ready(Ok(resp))
    }
}

#[cfg(unix)]
#[tokio::test]
async fn decomposition_reuses_one_checkout_and_hands_off_only_the_approved_revision() {
    let (_repo, origin, clone) = seed_repo_with_local_check();
    let temp = tempdir().unwrap();
    let wt_base = temp.path().join("wt");
    let child = |id: &str| {
        json!({
            "local_id":id,"title":format!("Operation {id}"),"scope_summary":"Vertical slice",
            "acceptance_criteria":["Works"],"subsystems":["agent"],
            "estimated_review_surface":{"files_changed_band":"small","crates_or_dirs":["src"],"risk_level":"low"},
            "depends_on_local":[],"depends_on_existing":[],"requires_human_merge":false,
            "body_markdown":"Verify the operation."
        })
    };
    let draft = |rationale: &str| {
        json!({
            "stage":"decomposition","schema_version":1,"summary":"Two increments","verdict":"proposed",
            "rationale":rationale,"parent_disposition":"replace_with_children",
            "children":[child("c1"),child("c2")]
        })
    };
    let critique = |verdict: &str| {
        json!({
            "stage":"decomposition_critique","schema_version":1,"summary":"Review","verdict":verdict,
            "findings":[{"severity":if verdict=="approve" {"non_blocking"} else {"blocking"},
                "category":"scope_gap","target":"c2","message":"Include integration tests"}],
            "missing_decisions":[]
        })
    };
    let replies = [
        json!({"schema_version":1,"stage":"readiness","summary":"Large","verdict":"too_complex",
            "complexity_rationale":"Two separate operations","suggested_subtasks":["Import","Export"],
            "questions":[],"resolution_evidence":[],"acceptance_criteria_checked":[],"assumptions":[]}),
        draft("Initial draft"),
        critique("revise"),
        draft("Integrated revision"),
        critique("approve"),
    ];
    for (index, reply) in replies.iter().enumerate() {
        let content = format!(
            "<!-- fabrica:output:start -->\n```json\n{reply}\n```\n<!-- fabrica:output:end -->"
        );
        let message = json!({"type":"assistant.message","data":{"content":content}});
        std::fs::write(
            temp.path().join(format!("reply-{index}")),
            format!("{message}\n"),
        )
        .unwrap();
    }
    let fake_copilot = write_exec_script(
        temp.path(),
        "fake-copilot",
        r#"#!/bin/sh
set -eu
while [ "$#" -gt 0 ]; do
  case "$1" in
    -C) workdir="$2"; shift 2 ;;
    --usage-output-file) usage="$2"; shift 2 ;;
    --add-dir) prompt="$2/prompt.md"; shift 2 ;;
    --model) model="$2"; shift 2 ;;
    *) shift ;;
  esac
done
dir=$(dirname "$0")
touch "$dir/calls"
index=$(wc -l < "$dir/calls" | tr -d ' ')
printf '%s\t%s\n' "$workdir" "$model" >> "$dir/calls"
case "$index" in
  1) grep -q 'Two separate operations' "$prompt" ;;
  2) grep -q 'Initial draft' "$prompt" ;;
  3) grep -q 'Include integration tests' "$prompt" ;;
  4) grep -q 'Integrated revision' "$prompt" ;;
esac
printf '{"input_tokens":100,"output_tokens":50,"ai_credits":0.5}\n' > "$usage"
cat "$dir/reply-$index"
"#,
    );
    let overrides = CliOverrides {
        decomposition_mode: Some(DecompositionMode::Auto),
        decomposition_max_credits: Some(2.0),
        ..Default::default()
    };
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    let (mut runner, api, logs) = mvp_runner(
        &origin,
        &clone,
        &wt_base,
        &fake_copilot,
        overrides,
        shutdown_rx,
    );
    let outcome = runner.run_once().await.unwrap();
    let logs = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    let CycleOutcome::DecompositionProposed {
        issue_number: 11,
        proposal_id,
    } = outcome
    else {
        panic!("unexpected {outcome:?}: {logs}");
    };
    let calls = std::fs::read_to_string(temp.path().join("calls")).unwrap();
    let calls: Vec<_> = calls
        .lines()
        .map(|line| line.split_once('\t').unwrap())
        .collect();
    assert_eq!(calls.len(), 5);
    assert!(calls[0].0.contains("readiness-11"));
    assert!(calls[1].0.contains("decomposition-11"));
    assert!(calls[1..].iter().all(|call| call.0 == calls[1].0));
    assert_ne!(calls[1].1, calls[2].1);
    assert_eq!(calls[1..3], calls[3..5]);
    assert!(std::fs::read_dir(wt_base).unwrap().next().is_none());
    assert_eq!(
        logs.matches("\"event\":\"decomposition.started\"").count(),
        1
    );
    assert_eq!(
        logs.matches("\"event\":\"decomposition.critique_completed\"")
            .count(),
        2
    );
    assert_eq!(
        logs.matches("\"event\":\"decomposition.proposed\"").count(),
        1
    );
    let api = api.lock().unwrap();
    assert_eq!(api.posted_comments.len(), 1);
    let (number, comment) = &api.posted_comments[0];
    assert_eq!(*number, 11);
    assert!(comment.contains(&format!("<!-- fabrica:decomposition v=1 id={proposal_id} ")));
    assert!(comment.contains("Integrated revision"));
    assert!(!comment.contains("Initial draft"));
    assert_eq!(api.backlog_edits, 2); // Claim, then release.
    assert!(
        api.backlog_body
            .contains("Decomposition proposed; awaiting human approval")
    );
    assert_eq!(api.issues[&11]["assignees"][0]["login"], "maintainer-alice");
    assert!(api.lock_ref_sha.is_none());
}

#[cfg(unix)]
#[tokio::test]
async fn end_to_end_stage1_to_stage3_with_real_git_worktree_local_check_retry_and_backlog_lock() {
    // Seed only this test process; never mutate the parallel test harness environment.
    if std::env::var("FABRICA_TELEMETRY_READ_TOKEN").as_deref() != Ok("synthetic-read-only") {
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "end_to_end_stage1_to_stage3_with_real_git_worktree_local_check_retry_and_backlog_lock"])
            .env("FABRICA_TELEMETRY_READ_TOKEN", "synthetic-read-only")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    let (_repo_tmp, origin, clone) = seed_repo_with_local_check();
    let wt_tmp = tempdir().unwrap();
    let bin_tmp = tempdir().unwrap();

    // Fake `copilot` CLI binary implementing readiness, implementation, and ci_fix stages
    let fake_copilot = write_exec_script(
        bin_tmp.path(),
        "fake-copilot",
        r#"#!/bin/sh
test -z "${FABRICA_TELEMETRY_READ_TOKEN+x}" || exit 2
WORKDIR=""
USAGE_FILE=""
EPHEMERAL_DIR=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    -C) WORKDIR="$2"; shift 2 ;;
    --usage-output-file) USAGE_FILE="$2"; shift 2 ;;
    --add-dir) EPHEMERAL_DIR="$2"; shift 2 ;;
    *) shift 1 ;;
  esac
done

PROMPT_FILE="$EPHEMERAL_DIR/prompt.md"
printf '{"input_tokens":100,"output_tokens":50,"ai_credits":0.5}\n' > "$USAGE_FILE"

if grep -q 'stage (`readiness`)' "$PROMPT_FILE"; then
  printf '{"type":"assistant.message","data":{"content":"<!-- fabrica:output:start -->\\n```json\\n{\\"schema_version\\":1,\\"stage\\":\\"readiness\\",\\"summary\\":\\"Ready for implementation.\\",\\"verdict\\":\\"ready\\",\\"questions\\":[],\\"resolution_evidence\\":[],\\"complexity_rationale\\":null,\\"suggested_subtasks\\":[],\\"acceptance_criteria_checked\\":[\\"AC1\\"],\\"assumptions\\":[]}\\n```\\n<!-- fabrica:output:end -->"}}\n'
  exit 0
fi

if grep -q 'stage (`implementation`)' "$PROMPT_FILE"; then
  cd "$WORKDIR" || exit 1
  echo "initial implementation without marker" > feature.txt
  git -c user.name="Synthetic Bot" -c user.email="bot@example.invalid" add feature.txt
  git -c user.name="Synthetic Bot" -c user.email="bot@example.invalid" commit -m "feat: add feature.txt" >/dev/null 2>&1
  printf '{"type":"assistant.message","data":{"content":"<!-- fabrica:output:start -->\\n```json\\n{\\"schema_version\\":1,\\"stage\\":\\"implementation\\",\\"summary\\":\\"Added feature.txt.\\",\\"status\\":\\"completed\\",\\"commit_summary\\":\\"feat: add feature.txt\\",\\"pr_title\\":\\"feat: implement issue 11\\",\\"pr_summary_bullets\\":[\\"Add feature.txt\\"],\\"tests_run\\":[{\\"command\\":\\"FAKE_ADVISORY_TEST\\",\\"passed\\":true}],\\"blocking_reason\\":null}\\n```\\n<!-- fabrica:output:end -->"}}\n'
  exit 0
fi

if grep -q 'stage (`ci_fix`)' "$PROMPT_FILE"; then
  cd "$WORKDIR" || exit 1
  echo "MARKER_FIXED" >> feature.txt
  git -c user.name="Synthetic Bot" -c user.email="bot@example.invalid" add feature.txt
  git -c user.name="Synthetic Bot" -c user.email="bot@example.invalid" commit -m "fix: add MARKER_FIXED for check.sh" >/dev/null 2>&1
  printf '{"type":"assistant.message","data":{"content":"<!-- fabrica:output:start -->\\n```json\\n{\\"schema_version\\":1,\\"stage\\":\\"ci_fix\\",\\"summary\\":\\"Added MARKER_FIXED.\\",\\"status\\":\\"fixed\\",\\"root_cause\\":\\"Missing marker\\",\\"failing_checks\\":[\\"./check.sh\\"],\\"changes_summary\\":\\"Appended MARKER_FIXED\\",\\"tests_run\\":[],\\"blocking_reason\\":null}\\n```\\n<!-- fabrica:output:end -->"}}\n'
  exit 0
fi

echo "unexpected prompt" >&2
exit 1
"#,
    );
    let wt_base = wt_tmp.path().join("wt");
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    let (mut runner, shared_api_state, log_buf) = mvp_runner(
        &origin,
        &clone,
        &wt_base,
        &fake_copilot,
        CliOverrides::default(),
        shutdown_rx,
    );
    let outcome = runner.run_once().await.unwrap();
    verify_mvp(&outcome, &origin, &wt_base, &log_buf, &shared_api_state);
}

#[cfg(unix)]
fn mvp_runner(
    origin: &Path,
    clone: &Path,
    wt_base: &Path,
    fake_copilot: &Path,
    cli_overrides: CliOverrides,
    shutdown_rx: watch::Receiver<bool>,
) -> (
    IssueAgentRunner,
    Arc<Mutex<MockGitHubApiState>>,
    SharedBuffer,
) {
    mvp_runner_with(
        origin,
        clone,
        wt_base,
        fake_copilot,
        cli_overrides,
        shutdown_rx,
        |_, _| {},
    )
}

#[cfg(unix)]
fn mvp_runner_with(
    origin: &Path,
    clone: &Path,
    wt_base: &Path,
    fake_copilot: &Path,
    cli_overrides: CliOverrides,
    shutdown_rx: watch::Receiver<bool>,
    configure: impl FnOnce(&mut RunnerPorts, &Arc<Mutex<MockGitHubApiState>>),
) -> (
    IssueAgentRunner,
    Arc<Mutex<MockGitHubApiState>>,
    SharedBuffer,
) {
    let mut api_state = MockGitHubApiState {
        origin: origin.to_owned(),
        pr_author: "agent-alpha",
        backlog_body: "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 11 | #11 Bootstrap Agent MVP | `agent` | | Ready | #9 |
"
        .to_string(),
        ..Default::default()
    };
    api_state.issues.insert(
        9,
        json!({
            "number": 9,
            "title": "Backlog parser",
            "state": "closed",
            "state_reason": "completed",
            "user": {"login": "maintainer-alice", "type": "User"},
            "labels": [],
            "assignees": []
        }),
    );
    api_state.issues.insert(
        11,
        json!({
            "number": 11,
            "title": "Bootstrap Agent MVP",
            "body": "Implement feature.txt with MARKER_FIXED.",
            "state": "open",
            "created_at": "2026-12-10T14:00:00Z",
            "user": {"login": "maintainer-alice", "type": "User"},
            "labels": [{"name": "enhancement"}],
            "assignees": []
        }),
    );

    let shared_api_state = Arc::new(Mutex::new(api_state));
    let gh_exec = MockGitHubApiExecutor {
        state: shared_api_state.clone(),
    };
    let gh_client =
        Arc::new(GhClient::with_executor(gh_exec, None, SecretRedactor::new()).without_sleep());

    let shared_redactor = Arc::new(RwLock::new(SecretRedactor::new()));
    let log_buf = SharedBuffer::default();
    let logger = Arc::new(StructuredLogger::with_writer(
        LogFormat::Json,
        LogLevel::Debug,
        shared_redactor.clone(),
        Box::new(log_buf.clone()),
    ));
    let metrics = Arc::new(NoopMetricsSink);
    let harness = Arc::new(
        CopilotStageHarness::new(
            shared_redactor.clone(),
            logger.clone(),
            metrics.clone(),
            Arc::new(NoReadOnlyCredentialProvider),
            Arc::new(GitWorktreeVerifier::default()),
        )
        .with_binaries(fake_copilot.display().to_string(), "gh"),
    );

    let wt_mgr = WorktreeManager::new(clone, wt_base, &[]).unwrap();

    let mut config = FabricaConfig::default();
    config.checks.local_command = Some("./check.sh".to_string());
    config.copilot.sandbox = false;

    let ctx = RunnerContext {
        repo: "example-org/example-repo".to_string(),
        default_branch: "main".to_string(),
        backlog_target: BacklogTarget::Issue { issue_number: 1 },
        agent_login: "agent-alpha".to_string(),
        run_id: "e2e-run-1".to_string(),
        host_profile: detect_host_profile(),
        copilot_home: None,
        gh_token: None,
        explicit_config_path: None,
        cli_overrides,
        env_overrides: EnvOverrides::default(),
    };
    let mut ports = RunnerPorts {
        github: Arc::new(GitHubAgentAdapter::new(gh_client.clone())),
        backlog: Arc::new(GitHubBacklogAdapter::with_runtime(
            gh_client.clone(),
            logger.clone(),
            metrics.clone(),
            "agent-alpha",
            "e2e-run-1",
            Some("main".to_string()),
            InstantLockRuntime,
        )),
        git: Arc::new(GitWorkspaceAdapter::new(clone, wt_mgr)),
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

    configure(&mut ports, &shared_api_state);
    (
        IssueAgentRunner::new(config, ctx, ports).with_observation(gh_client),
        shared_api_state,
        log_buf,
    )
}

#[cfg(unix)]
fn verify_mvp(
    outcome: &CycleOutcome,
    origin: &Path,
    wt_base: &Path,
    log_buf: &SharedBuffer,
    shared_api_state: &Mutex<MockGitHubApiState>,
) {
    assert_eq!(
        outcome,
        &CycleOutcome::PrOpened {
            issue_number: 11,
            pr_number: 42,
            branch: "issue/11-bootstrap-agent-mvp".to_string(),
            local_fix_attempts: 1,
        }
    );

    // 1. Verify the real bare origin received the pushed feature branch with both commits
    let remote_ref_out = Command::new("git")
        .arg("--git-dir")
        .arg(origin)
        .args(["rev-parse", "refs/heads/issue/11-bootstrap-agent-mvp"])
        .output()
        .expect("git --git-dir rev-parse");
    assert!(
        remote_ref_out.status.success(),
        "remote branch missing: {}",
        String::from_utf8_lossy(&remote_ref_out.stderr)
    );
    let remote_ref = String::from_utf8_lossy(&remote_ref_out.stdout)
        .trim()
        .to_string();
    assert_eq!(remote_ref.len(), 40);

    let count_out = Command::new("git")
        .arg("--git-dir")
        .arg(origin)
        .args([
            "rev-list",
            "--count",
            "refs/heads/main..refs/heads/issue/11-bootstrap-agent-mvp",
        ])
        .output()
        .expect("git --git-dir rev-list");
    assert!(count_out.status.success());
    let commit_count = String::from_utf8_lossy(&count_out.stdout)
        .trim()
        .to_string();
    assert_eq!(commit_count, "2");

    // 2. Verify all temporary worktrees were cleaned up on disk
    let remaining_entries: Vec<_> = std::fs::read_dir(wt_base)
        .unwrap()
        .filter_map(Result::ok)
        .collect();
    assert!(
        remaining_entries.is_empty(),
        "expected all worktrees cleaned up, found: {remaining_entries:?}"
    );

    // 3. Verify structured NDJSON telemetry includes runner_gate command.completed & pr.opened
    let logs = String::from_utf8(log_buf.0.lock().unwrap().clone()).unwrap();
    assert!(logs.contains("\"event\":\"work.claimed\""));
    assert!(logs.contains("\"event\":\"command.completed\""));
    assert!(logs.contains("\"source\":\"runner_gate\""));
    assert!(logs.contains("\"event\":\"pr.opened\""));
    assert!(logs.contains("\"event\":\"lock.released\""));

    // 4. Verify GitHub PR body, needs-review label, Backlog Issue surgical update, and lock release
    let final_api = shared_api_state.lock().unwrap();
    let pr_payload = final_api.created_pr.as_ref().expect("PR should be created");
    let pr_body = pr_payload["body"].as_str().unwrap();
    assert!(pr_body.contains("Closes #11"));
    assert!(pr_body.contains("## Validation"));
    assert!(pr_body.contains("./check.sh"));
    assert!(pr_body.contains("**PASSED**"));
    assert!(pr_body.contains("local fix attempts: 1"));
    assert!(!pr_body.contains("FAKE_ADVISORY_TEST"));
    assert!(pr_body.contains("<!-- fabrica:trace v=1 issue=11"));
    assert!(final_api.pr_labels.iter().any(|l| l == LABEL_NEEDS_REVIEW));
    assert!(final_api.backlog_body.contains("`@agent-alpha`"));
    assert!(
        final_api
            .backlog_body
            .contains("PR #42 awaiting checks/review")
    );
    assert!(
        final_api.lock_ref_sha.is_none(),
        "backlog lock ref must be released"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn graceful_shutdown_tears_down_active_copilot_process_group_and_cleans_worktree() {
    let (_repo_tmp, _origin, clone) = seed_repo_with_local_check();
    let wt_tmp = tempdir().unwrap();
    let bin_tmp = tempdir().unwrap();

    let sleeping_copilot = write_exec_script(
        bin_tmp.path(),
        "sleep-copilot",
        "#!/bin/sh\nsleep 30 &\nwait\n",
    );

    let mut api_state = MockGitHubApiState {
        backlog_body: "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 11 | #11 Long stage | `agent` | `@agent-alpha` | In progress | None |
"
        .to_string(),
        ..Default::default()
    };
    api_state.issues.insert(
        11,
        json!({
            "number": 11,
            "title": "Long stage",
            "body": "Work",
            "state": "open",
            "user": {"login": "maintainer-alice", "type": "User"},
            "labels": [],
            "assignees": [{"login": "agent-alpha", "type": "User"}]
        }),
    );

    let shared_api_state = Arc::new(Mutex::new(api_state));
    let gh_exec = MockGitHubApiExecutor {
        state: shared_api_state.clone(),
    };
    let gh_client =
        Arc::new(GhClient::with_executor(gh_exec, None, SecretRedactor::new()).without_sleep());

    let shared_redactor = Arc::new(RwLock::new(SecretRedactor::new()));
    let logger = Arc::new(StructuredLogger::with_writer(
        LogFormat::Json,
        LogLevel::Info,
        shared_redactor.clone(),
        Box::new(SharedBuffer::default()),
    ));
    let metrics = Arc::new(NoopMetricsSink);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let harness = Arc::new(
        CopilotStageHarness::new(
            shared_redactor.clone(),
            logger.clone(),
            metrics.clone(),
            Arc::new(NoReadOnlyCredentialProvider),
            Arc::new(GitWorktreeVerifier::default()),
        )
        .with_binaries(sleeping_copilot.display().to_string(), "gh")
        .with_teardown_grace(Duration::from_millis(200)),
    );

    let wt_base = wt_tmp.path().join("wt");
    let wt_mgr = WorktreeManager::new(&clone, &wt_base, &[]).unwrap();

    let mut config = FabricaConfig::default();
    config.copilot.sandbox = false;

    let ctx = RunnerContext {
        repo: "example-org/example-repo".to_string(),
        default_branch: "main".to_string(),
        backlog_target: BacklogTarget::Issue { issue_number: 1 },
        agent_login: "agent-alpha".to_string(),
        run_id: "e2e-shutdown".to_string(),
        host_profile: detect_host_profile(),
        copilot_home: None,
        gh_token: None,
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
            "agent-alpha",
            "e2e-shutdown",
            Some("main".to_string()),
            InstantLockRuntime,
        )),
        git: Arc::new(GitWorkspaceAdapter::new(&clone, wt_mgr)),
        decomposition_planner: Arc::new(fabrica_stage_decomposition::SplitPlanner),
        stage_runner: Arc::new(CopilotStageRunner::new(harness, shutdown_rx.clone())),
        local_checks: Arc::new(
            SystemLocalCheckRunner::new(shared_redactor.clone(), shutdown_rx.clone())
                .with_teardown_grace(Duration::from_millis(200)),
        ),
        runtime: Arc::new(SystemAgentRuntime::new(shutdown_rx)),
        telemetry: logger,
        metrics,
        redactor: shared_redactor,
    };

    let trigger = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(250)).await;
        let _ = shutdown_tx.send(true);
    });

    let started = Instant::now();
    let mut runner = IssueAgentRunner::new(config, ctx, ports);
    let outcome = runner.run_once().await.unwrap();
    trigger.await.unwrap();

    assert_eq!(outcome, CycleOutcome::Shutdown);
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "expected prompt shutdown teardown, took {:?}",
        started.elapsed()
    );

    let remaining_entries: Vec<_> = std::fs::read_dir(&wt_base)
        .unwrap()
        .filter_map(Result::ok)
        .collect();
    assert!(
        remaining_entries.is_empty(),
        "expected readiness worktree cleaned up after shutdown, found: {remaining_entries:?}"
    );
    assert!(
        shared_api_state.lock().unwrap().posted_comments.is_empty(),
        "shutdown should not post escalation comments"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn two_runners_sharing_clone_failed_setup_preserves_peer_worktree_and_escalates_with_owner() {
    let (_repo_tmp, _origin, clone) = seed_repo_with_local_check();
    let wt_root = tempdir().unwrap();
    let bin_tmp = tempdir().unwrap();

    // Fake `copilot` CLI returning `ready` for Stage 2 so Stage 3 triggers `create_feature_worktree`.
    let fake_copilot = write_exec_script(
        bin_tmp.path(),
        "readiness-only-copilot",
        r#"#!/bin/sh
USAGE_FILE=""
EPHEMERAL_DIR=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    --usage-output-file) USAGE_FILE="$2"; shift 2 ;;
    --add-dir) EPHEMERAL_DIR="$2"; shift 2 ;;
    *) shift 1 ;;
  esac
done

PROMPT_FILE="$EPHEMERAL_DIR/prompt.md"
printf '{"input_tokens":50,"output_tokens":20,"ai_credits":0.2}\n' > "$USAGE_FILE"

if grep -q 'stage (`readiness`)' "$PROMPT_FILE"; then
  printf '{"type":"assistant.message","data":{"content":"<!-- fabrica:output:start -->\\n```json\\n{\\"schema_version\\":1,\\"stage\\":\\"readiness\\",\\"summary\\":\\"Ready.\\",\\"verdict\\":\\"ready\\",\\"questions\\":[],\\"resolution_evidence\\":[],\\"complexity_rationale\\":null,\\"suggested_subtasks\\":[],\\"acceptance_criteria_checked\\":[\\"AC1\\"],\\"assumptions\\":[]}\\n```\\n<!-- fabrica:output:end -->"}}\n'
  exit 0
fi

echo "unexpected stage invocation" >&2
exit 1
"#,
    );

    // Runner 1 (Beatriz) holds a live feature worktree for issue #45 on the shared clone.
    let beatriz_base =
        fabrica_core::worktree::agent_worktree_base_dir(wt_root.path(), "agent-beatriz[bot]");
    let beatriz_mgr = WorktreeManager::new(&clone, &beatriz_base, &[])
        .unwrap()
        .with_holder(fabrica_core::worktree::WorktreeHolder {
            agent_login: "agent-beatriz[bot]".to_string(),
            run_id: "beatriz-run-45".to_string(),
            pid: std::process::id(),
        });
    let beatriz_wt = beatriz_mgr
        .create_feature_worktree(45, "Implement read-only GitHub timeline reconciler")
        .unwrap();
    let beatriz_path = beatriz_wt.path().to_path_buf();
    let beatriz_local_branch = beatriz_wt.local_branch().unwrap().to_string();
    let beatriz_wip = beatriz_path.join("reconciler.rs");
    std::fs::write(&beatriz_wip, "// beatriz live implementation\n").unwrap();

    // Runner 2 (Alejandro) shares the same clone with its own per-agent worktree root.
    let alejandro_base =
        fabrica_core::worktree::agent_worktree_base_dir(wt_root.path(), "agent-alejandro[bot]");
    let alejandro_mgr = WorktreeManager::new(&clone, &alejandro_base, &[])
        .unwrap()
        .with_holder(fabrica_core::worktree::WorktreeHolder {
            agent_login: "agent-alejandro[bot]".to_string(),
            run_id: "alejandro-run-45".to_string(),
            pid: 4646,
        });

    let mut api_state = MockGitHubApiState {
        backlog_body: "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 45 | #45 Implement read-only GitHub timeline reconciler | `agent` | `@agent-alejandro[bot]` | In progress | None |
"
        .to_string(),
        ..Default::default()
    };
    api_state.issues.insert(
        45,
        json!({
            "number": 45,
            "title": "Implement read-only GitHub timeline reconciler",
            "body": "Implement reconciler.",
            "state": "open",
            "user": {"login": "maintainer-alice", "type": "User"},
            "labels": [],
            "assignees": []
        }),
    );

    let shared_api_state = Arc::new(Mutex::new(api_state));
    let gh_exec = MockGitHubApiExecutor {
        state: shared_api_state.clone(),
    };
    let gh_client =
        Arc::new(GhClient::with_executor(gh_exec, None, SecretRedactor::new()).without_sleep());

    let shared_redactor = Arc::new(RwLock::new(SecretRedactor::new()));
    let logger = Arc::new(StructuredLogger::with_writer(
        LogFormat::Json,
        LogLevel::Info,
        shared_redactor.clone(),
        Box::new(SharedBuffer::default()),
    ));
    let metrics = Arc::new(NoopMetricsSink);
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);

    let harness = Arc::new(
        CopilotStageHarness::new(
            shared_redactor.clone(),
            logger.clone(),
            metrics.clone(),
            Arc::new(NoReadOnlyCredentialProvider),
            Arc::new(GitWorktreeVerifier::default()),
        )
        .with_binaries(fake_copilot.display().to_string(), "gh"),
    );

    let mut config = FabricaConfig::default();
    config.copilot.sandbox = false;

    let ctx = RunnerContext {
        repo: "example-org/example-repo".to_string(),
        default_branch: "main".to_string(),
        backlog_target: BacklogTarget::Issue { issue_number: 1 },
        agent_login: "agent-alejandro[bot]".to_string(),
        run_id: "alejandro-run-45".to_string(),
        host_profile: detect_host_profile(),
        copilot_home: None,
        gh_token: None,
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
            "agent-alejandro[bot]",
            "alejandro-run-45",
            Some("main".to_string()),
            InstantLockRuntime,
        )),
        git: Arc::new(GitWorkspaceAdapter::new(&clone, alejandro_mgr)),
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

    let mut runner = IssueAgentRunner::new(config, ctx, ports);
    let outcome = runner.run_once().await.unwrap();

    assert_eq!(
        outcome,
        CycleOutcome::Escalated {
            issue_number: 45,
            reason_code: "worktree_setup_failed".to_string(),
        }
    );

    // 1. Escalation diagnostics record Beatriz's owner metadata and worktree path.
    let final_api = shared_api_state.lock().unwrap();
    let (_, comment) = final_api
        .posted_comments
        .iter()
        .find(|(num, _)| *num == 45)
        .expect("escalation comment should be posted on issue #45");
    assert!(comment.contains("`worktree_setup_failed`"));
    assert!(comment.contains("@agent-beatriz[bot]"));
    assert!(comment.contains("beatriz-run-45"));
    assert!(comment.contains(&beatriz_path.display().to_string()));
    assert!(comment.contains("No pre-existing local worktree or branch was modified."));
    drop(final_api);

    // 2. Alejandro's own per-agent worktree directory has no leftover worktrees.
    let alejandro_entries: Vec<_> = std::fs::read_dir(&alejandro_base)
        .unwrap()
        .filter_map(Result::ok)
        .collect();
    assert!(
        alejandro_entries.is_empty(),
        "expected Alejandro's worktree dir clean, found: {alejandro_entries:?}"
    );

    // 3. Beatriz's live worktree, uncommitted file, and branch all survive untouched.
    assert!(
        beatriz_path.exists(),
        "Beatriz's live worktree must survive Alejandro's setup failure"
    );
    assert_eq!(
        std::fs::read_to_string(&beatriz_wip).unwrap(),
        "// beatriz live implementation\n"
    );
    assert!(
        !run_git(&clone, &["branch", "--list", &beatriz_local_branch]).is_empty(),
        "Beatriz's local branch must survive"
    );

    beatriz_wt.cleanup().unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn crashed_runner_dead_worktree_is_reaped_on_retry_and_emits_telemetry() {
    let (_repo_tmp, origin, clone) = seed_repo_with_local_check();
    let wt_root = tempdir().unwrap();
    let bin_tmp = tempdir().unwrap();

    // Spawn and immediately reap a short-lived child to get a guaranteed-dead OS PID.
    let mut dead_child = Command::new("/bin/sh")
        .args(["-c", "exit 0"])
        .spawn()
        .expect("spawn short-lived child");
    let dead_pid = dead_child.id();
    let _ = dead_child.wait().expect("reap short-lived child");

    // Fake `copilot` CLI returning `ready` for Stage 2 and committing a file for Stage 3.
    let fake_copilot = write_exec_script(
        bin_tmp.path(),
        "crash-retry-copilot",
        r#"#!/bin/sh
WORKDIR=""
USAGE_FILE=""
EPHEMERAL_DIR=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    -C) WORKDIR="$2"; shift 2 ;;
    --usage-output-file) USAGE_FILE="$2"; shift 2 ;;
    --add-dir) EPHEMERAL_DIR="$2"; shift 2 ;;
    *) shift 1 ;;
  esac
done

PROMPT_FILE="$EPHEMERAL_DIR/prompt.md"
printf '{"input_tokens":50,"output_tokens":20,"ai_credits":0.2}\n' > "$USAGE_FILE"

if grep -q 'stage (`readiness`)' "$PROMPT_FILE"; then
  printf '{"type":"assistant.message","data":{"content":"<!-- fabrica:output:start -->\\n```json\\n{\\"schema_version\\":1,\\"stage\\":\\"readiness\\",\\"summary\\":\\"Ready.\\",\\"verdict\\":\\"ready\\",\\"questions\\":[],\\"resolution_evidence\\":[],\\"complexity_rationale\\":null,\\"suggested_subtasks\\":[],\\"acceptance_criteria_checked\\":[\\"AC1\\"],\\"assumptions\\":[]}\\n```\\n<!-- fabrica:output:end -->"}}\n'
  exit 0
fi

if grep -q 'stage (`implementation`)' "$PROMPT_FILE"; then
  cd "$WORKDIR" || exit 1
  printf 'MARKER_FIXED\n' > feature.txt
  git -c user.name="Synthetic Bot" -c user.email="bot@example.invalid" add feature.txt
  git -c user.name="Synthetic Bot" -c user.email="bot@example.invalid" commit -q -m "feat: recover after crash"
  printf '{"type":"assistant.message","data":{"content":"<!-- fabrica:output:start -->\\n```json\\n{\\"schema_version\\":1,\\"stage\\":\\"implementation\\",\\"summary\\":\\"Recovered cleanly.\\",\\"status\\":\\"completed\\",\\"commit_summary\\":\\"feat: recover after crash\\",\\"pr_title\\":\\"feat: recover after crash\\",\\"pr_summary_bullets\\":[\\"Reaped dead worktree\\"],\\"tests_run\\":[],\\"blocking_reason\\":null}\\n```\\n<!-- fabrica:output:end -->"}}\n'
  exit 0
fi

echo "unexpected stage invocation" >&2
exit 1
"#,
    );

    // Crashed sibling runner (Beatriz, dead PID) left behind an orphaned worktree for issue #90.
    let beatriz_base =
        fabrica_core::worktree::agent_worktree_base_dir(wt_root.path(), "agent-beatriz[bot]");
    let crashed_beatriz = WorktreeManager::new(&clone, &beatriz_base, &[])
        .unwrap()
        .with_holder(fabrica_core::worktree::WorktreeHolder {
            agent_login: "agent-beatriz[bot]".to_string(),
            run_id: "beatriz-crashed-90".to_string(),
            pid: dead_pid,
        });
    let orphaned_wt = crashed_beatriz
        .create_feature_worktree(90, "Reap stale Fabrica worktrees")
        .unwrap();
    let orphaned_path = orphaned_wt.path().to_path_buf();
    std::fs::write(orphaned_path.join("unpushed.txt"), "discard me\n").unwrap();
    std::mem::forget(orphaned_wt); // Simulate SIGKILL.

    // Live runner (Alejandro) retries issue #90 on the shared clone.
    let alejandro_base =
        fabrica_core::worktree::agent_worktree_base_dir(wt_root.path(), "agent-alejandro[bot]");
    let alejandro_mgr = WorktreeManager::new(&clone, &alejandro_base, &[])
        .unwrap()
        .with_holder(fabrica_core::worktree::WorktreeHolder {
            agent_login: "agent-alejandro[bot]".to_string(),
            run_id: "alejandro-run-90".to_string(),
            pid: std::process::id(),
        });

    let mut api_state = MockGitHubApiState {
        origin,
        pr_author: "agent-alejandro[bot]",
        backlog_body: "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 90 | #90 Reap stale Fabrica worktrees | `git`, `agent` | `@agent-alejandro[bot]` | In progress | None |
"
        .to_string(),
        ..Default::default()
    };
    api_state.issues.insert(
        90,
        json!({
            "number": 90,
            "title": "Reap stale Fabrica worktrees",
            "body": "Automatically reap dead worktrees.",
            "state": "open",
            "user": {"login": "maintainer-alice", "type": "User"},
            "labels": [],
            "assignees": []
        }),
    );

    let shared_api_state = Arc::new(Mutex::new(api_state));
    let gh_client = Arc::new(
        GhClient::with_executor(
            MockGitHubApiExecutor {
                state: shared_api_state.clone(),
            },
            None,
            SecretRedactor::new(),
        )
        .without_sleep(),
    );

    let log_buf = SharedBuffer::default();
    let shared_redactor = Arc::new(RwLock::new(SecretRedactor::new()));
    let logger = Arc::new(StructuredLogger::with_writer(
        LogFormat::Json,
        LogLevel::Info,
        shared_redactor.clone(),
        Box::new(log_buf.clone()),
    ));
    let metrics = Arc::new(NoopMetricsSink);
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);

    let harness = Arc::new(
        CopilotStageHarness::new(
            shared_redactor.clone(),
            logger.clone(),
            metrics.clone(),
            Arc::new(NoReadOnlyCredentialProvider),
            Arc::new(GitWorktreeVerifier::default()),
        )
        .with_binaries(fake_copilot.display().to_string(), "gh"),
    );

    let mut config = FabricaConfig::default();
    config.copilot.sandbox = false;

    let ctx = RunnerContext {
        repo: "example-org/example-repo".to_string(),
        default_branch: "main".to_string(),
        backlog_target: BacklogTarget::Issue { issue_number: 1 },
        agent_login: "agent-alejandro[bot]".to_string(),
        run_id: "alejandro-run-90".to_string(),
        host_profile: detect_host_profile(),
        copilot_home: None,
        gh_token: None,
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
            "agent-alejandro[bot]",
            "alejandro-run-90",
            Some("main".to_string()),
            InstantLockRuntime,
        )),
        git: Arc::new(GitWorkspaceAdapter::new(&clone, alejandro_mgr)),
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

    let mut runner = IssueAgentRunner::new(config, ctx, ports);
    let outcome = runner.run_once().await.unwrap();

    assert!(
        matches!(
            outcome,
            CycleOutcome::PrOpened {
                issue_number: 90,
                ..
            }
        ),
        "expected PR opened after reaping dead worktree, got {outcome:?}"
    );
    assert!(
        !orphaned_path.exists(),
        "dead sibling worktree must be reaped automatically"
    );
    let logs = String::from_utf8(log_buf.0.lock().unwrap().clone()).unwrap();
    assert!(!logs.contains("\"event\":\"pr.draft_unsupported\""));
    assert!(
        logs.contains("\"event\":\"worktree.reaped\""),
        "expected worktree.reaped telemetry event in logs: {logs}"
    );
    assert!(logs.contains("\"owner_agent\":\"agent-beatriz[bot]\""));
    assert!(logs.contains("\"reason\":\"dead_pid\""));
}
