use crate::gh::{GhClient, GhError, GhExecutor};
use fabrica_core::backlog::is_valid_github_login;
use fabrica_core::config::{BacklogBackend, BacklogConfig, MergeStrategy};
use fabrica_core::init::{
    ADR_0002_LABELS, BACKLOG_ISSUE_LABEL, BACKLOG_ISSUE_TITLE, InitActionStatus, InitItemReport,
    STARTER_BACKLOG_ISSUE_BODY,
};

pub mod onboard;

#[derive(serde::Deserialize, PartialEq, Eq)]
pub struct OnboardingTarget {
    #[serde(skip)]
    pub operator: String,
    full_name: String,
    owner: Option<RepositoryOwner>,
    pub default_branch: String,
    has_issues: bool,
    allow_merge_commit: Option<bool>,
    allow_squash_merge: Option<bool>,
    allow_rebase_merge: Option<bool>,
    permissions: Option<RepositoryPermissions>,
}

#[derive(serde::Deserialize, PartialEq, Eq)]
struct RepositoryOwner {
    #[serde(rename = "type")]
    kind: String,
}

#[derive(serde::Deserialize, PartialEq, Eq)]
struct RepositoryPermissions {
    admin: Option<bool>,
}

impl OnboardingTarget {
    pub fn organization(&self) -> Option<&str> {
        if self.owner.as_ref()?.kind == "Organization" {
            return self.full_name.split_once('/').map(|(owner, _)| owner);
        }
        None
    }

    fn allows(&self, strategy: MergeStrategy) -> bool {
        let enabled = match strategy {
            MergeStrategy::Merge => self.allow_merge_commit,
            MergeStrategy::Squash => self.allow_squash_merge,
            MergeStrategy::Rebase => self.allow_rebase_merge,
        };
        enabled != Some(false)
    }
}

/// Resolve the operator and authoritative branch without following a repository rename
/// silently or falling back to a guessed default branch.
pub async fn onboarding_target<E: GhExecutor>(
    gh: &GhClient<E>,
    repo: &str,
) -> Result<OnboardingTarget, &'static str> {
    let (actor, _) = gh.whoami().await.map_err(|err| match err {
        GhError::SpawnFailed(_) => "cannot start gh; install the GitHub CLI and check PATH",
        _ => "cannot identify the operator; check gh authentication for GitHub.com",
    })?;
    if actor.is_bot || !is_valid_github_login(&actor.login) {
        return Err("use a human operator account authenticated with gh");
    }
    let response = gh
        .api_request("GET", &format!("/repos/{repo}"), None, false)
        .await
        .map_err(|_| "cannot read origin on GitHub; check repository access")?;
    let mut target: OnboardingTarget = serde_json::from_str(&response.body)
        .map_err(|_| "cannot confirm repository, default branch and Issues settings on GitHub")?;
    if !target.full_name.eq_ignore_ascii_case(repo) {
        return Err("GitHub repository differs from origin; check for a rename or transfer");
    }
    let branch = &target.default_branch;
    if branch.is_empty()
        || branch.contains(char::is_whitespace)
        || branch.contains(char::is_control)
    {
        return Err("cannot determine the default branch on GitHub");
    }
    if !target.has_issues {
        return Err("GitHub Issues is disabled; enable Issues in repository settings");
    }
    target.operator = actor.login;
    Ok(target)
}

/// Idempotently provisions ADR 0002 coordination labels and the configured backlog
/// on `repo` via [`GhClient`] (ADR 0005 `fabrica init`).
///
/// Returns `(ok, items)` so the caller can combine GitHub provisioning results with local
/// starter file scaffolding into a unified [`fabrica_core::init::InitReport`].
pub async fn provision_github_repository<E: GhExecutor>(
    gh: &GhClient<E>,
    repo: &str,
    dry_run: bool,
    backlog: &BacklogConfig,
) -> (bool, Vec<InitItemReport>) {
    let mut items = Vec::new();

    match gh.verify_repo_issues_enabled(repo).await {
        Ok(true) => {}
        Ok(false) => {
            items.push(InitItemReport {
                category: "repository".to_string(),
                target: repo.to_string(),
                status: InitActionStatus::Failed,
                message: "GitHub Issues is disabled on this repository; enable Issues in repository settings and re-run.".to_string(),
            });
            return (false, items);
        }
        Err(err) => {
            items.push(InitItemReport {
                category: "repository".to_string(),
                target: repo.to_string(),
                status: InitActionStatus::Failed,
                message: format!("unable to access GitHub repository: {err}"),
            });
            return (false, items);
        }
    }

    provision_setup(gh, repo, dry_run, backlog, None).await
}

/// Preview setup after `onboarding_target` has checked Issues. Never propose a second
/// central Backlog Issue for a checkout using a custom backlog.
pub async fn preview_setup<E: GhExecutor>(
    gh: &GhClient<E>,
    repo: &str,
    backlog: &BacklogConfig,
) -> Result<Vec<InitItemReport>, &'static str> {
    let (ok, items) = provision_setup(gh, repo, true, backlog, None).await;
    if !ok {
        let failed = items
            .iter()
            .find(|item| item.status == InitActionStatus::Failed);
        return Err(match failed.map(|item| item.category.as_str()) {
            Some("label") => "cannot list repository labels; check gh permissions",
            Some("backlog_pin") => "cannot inspect the Backlog Issue pin; check gh permissions",
            _ => {
                "cannot identify a unique open Backlog Issue; check access, labels and backlog configuration"
            }
        });
    }
    Ok(items)
}

async fn provision_setup<E: GhExecutor>(
    gh: &GhClient<E>,
    repo: &str,
    dry_run: bool,
    backlog: &BacklogConfig,
    approved: Option<&[InitItemReport]>,
) -> (bool, Vec<InitItemReport>) {
    // A live lookup can change even after the final preview recheck.
    let allowed = |category: &str, target: &str| {
        approved.is_none_or(|plan| {
            plan.iter().any(|item| {
                item.category == category
                    && item.target == target
                    && matches!(
                        item.status,
                        InitActionStatus::WouldCreate | InitActionStatus::WouldUpdate
                    )
            })
        })
    };
    let mut items = Vec::new();
    let existing_labels = match gh.list_labels(repo).await {
        Ok(labels) => labels,
        Err(err) => {
            items.push(InitItemReport {
                category: "label".to_string(),
                target: repo.to_string(),
                status: InitActionStatus::Failed,
                message: format!("failed to list repository labels: {err}"),
            });
            return (false, items);
        }
    };

    let mut ok = true;
    for spec in ADR_0002_LABELS {
        let exists = existing_labels
            .iter()
            .any(|l| l.eq_ignore_ascii_case(spec.name));
        if exists {
            items.push(InitItemReport {
                category: "label".to_string(),
                target: spec.name.to_string(),
                status: InitActionStatus::AlreadyExists,
                message: "already exists".to_string(),
            });
        } else if dry_run {
            items.push(InitItemReport {
                category: "label".to_string(),
                target: spec.name.to_string(),
                status: InitActionStatus::WouldCreate,
                message: format!("would create (#{}, {})", spec.color, spec.description),
            });
        } else if !allowed("label", spec.name) {
            return (false, items);
        } else {
            match gh
                .create_label(repo, spec.name, spec.color, spec.description)
                .await
            {
                Ok(()) => items.push(InitItemReport {
                    category: "label".to_string(),
                    target: spec.name.to_string(),
                    status: InitActionStatus::Created,
                    message: format!("created (#{})", spec.color),
                }),
                Err(err) => {
                    ok = false;
                    items.push(InitItemReport {
                        category: "label".to_string(),
                        target: spec.name.to_string(),
                        status: InitActionStatus::Failed,
                        message: format!("failed to create label: {err}"),
                    });
                    if approved.is_some() {
                        return (false, items);
                    }
                }
            }
        }
    }

    if backlog.backend == BacklogBackend::ProjectV2 {
        items.push(InitItemReport {
            category: "backlog".into(),
            target: "Projects v2 (verify separately)".into(),
            status: InitActionStatus::Skipped,
            message: String::new(),
        });
        return (ok, items);
    }
    let issues = if let Some(number) = backlog.issue {
        gh.get_issue(repo, number).await.map(|issue| {
            if issue.number == number
                && issue.pull_request.is_none()
                && issue.state.eq_ignore_ascii_case("open")
            {
                vec![issue]
            } else {
                Vec::new()
            }
        })
    } else {
        gh.list_open_issues_by_label(repo, &backlog.label)
            .await
            .map(|(issues, _)| issues)
    };
    let target = backlog
        .issue
        .map_or_else(|| backlog.label.clone(), |number| format!("#{number}"));
    match issues {
        Ok(issues) if issues.len() > 1 => {
            ok = false;
            let nums: Vec<String> = issues.iter().map(|i| format!("#{}", i.number)).collect();
            items.push(InitItemReport {
                category: "backlog_issue".to_string(),
                status: InitActionStatus::Failed,
                message: format!(
                    "found {} open issues labeled '{target}' ({}); expected at most 1",
                    issues.len(),
                    nums.join(", ")
                ),
                target,
            });
        }
        Ok(issues) if issues.len() == 1 => {
            let existing = &issues[0];
            items.push(InitItemReport {
                category: "backlog_issue".to_string(),
                target: format!("#{}", existing.number),
                status: InitActionStatus::AlreadyExists,
                message: format!("central Backlog Issue #{} already exists", existing.number),
            });
            match gh.is_issue_pinned(repo, existing.number).await {
                Ok(true) => {}
                Ok(false) if dry_run => {
                    items.push(InitItemReport {
                        category: "backlog_pin".to_string(),
                        target: format!("#{}", existing.number),
                        status: InitActionStatus::WouldUpdate,
                        message: format!("would pin Backlog Issue #{}", existing.number),
                    });
                }
                Ok(false) if !allowed("backlog_pin", &format!("#{}", existing.number)) => {
                    return (false, items);
                }
                Ok(false) => match gh.pin_issue(repo, existing.number).await {
                    Ok(()) => items.push(InitItemReport {
                        category: "backlog_pin".to_string(),
                        target: format!("#{}", existing.number),
                        status: InitActionStatus::Updated,
                        message: format!("pinned Backlog Issue #{}", existing.number),
                    }),
                    Err(err) => {
                        ok = false;
                        items.push(InitItemReport {
                            category: "backlog_pin".to_string(),
                            target: format!("#{}", existing.number),
                            status: InitActionStatus::Failed,
                            message: format!("failed to pin Backlog Issue: {err}"),
                        });
                    }
                },
                Err(err) => {
                    ok = false;
                    items.push(InitItemReport {
                        category: "backlog_pin".to_string(),
                        target: format!("#{}", existing.number),
                        status: InitActionStatus::Failed,
                        message: format!("failed to check Backlog Issue pin status: {err}"),
                    });
                }
            }
        }
        Ok(_) if backlog.issue.is_some() || backlog.label != BACKLOG_ISSUE_LABEL => {
            ok = false;
            items.push(InitItemReport {
                category: "backlog_issue".into(),
                status: InitActionStatus::Failed,
                message: format!("no open issue matches the configured backlog '{target}'"),
                target,
            });
        }
        Ok(_) => {
            if dry_run {
                items.push(InitItemReport {
                    category: "backlog_issue".to_string(),
                    target: BACKLOG_ISSUE_TITLE.to_string(),
                    status: InitActionStatus::WouldCreate,
                    message: format!(
                        "would create and pin '{BACKLOG_ISSUE_TITLE}' with label '{BACKLOG_ISSUE_LABEL}'"
                    ),
                });
            } else if !allowed("backlog_issue", BACKLOG_ISSUE_TITLE) {
                return (false, items);
            } else {
                match gh
                    .create_issue_with_options(
                        repo,
                        BACKLOG_ISSUE_TITLE,
                        STARTER_BACKLOG_ISSUE_BODY,
                        &[BACKLOG_ISSUE_LABEL.to_string()],
                        crate::gh::IssueCreation {
                            retry_server_errors: approved.is_none(),
                            ..Default::default()
                        },
                    )
                    .await
                {
                    Ok(created) => {
                        items.push(InitItemReport {
                            category: "backlog_issue".to_string(),
                            target: format!("#{}", created.number),
                            status: InitActionStatus::Created,
                            message: format!(
                                "created Backlog Issue #{} ({})",
                                created.number, created.url
                            ),
                        });
                        match gh.pin_issue(repo, created.number).await {
                            Ok(()) => items.push(InitItemReport {
                                category: "backlog_pin".to_string(),
                                target: format!("#{}", created.number),
                                status: InitActionStatus::Updated,
                                message: format!("pinned Backlog Issue #{}", created.number),
                            }),
                            Err(err) => {
                                ok = false;
                                items.push(InitItemReport {
                                    category: "backlog_pin".to_string(),
                                    target: format!("#{}", created.number),
                                    status: InitActionStatus::Failed,
                                    message: format!("failed to pin Backlog Issue: {err}"),
                                });
                            }
                        }
                    }
                    Err(err) => {
                        ok = false;
                        items.push(InitItemReport {
                            category: "backlog_issue".to_string(),
                            target: BACKLOG_ISSUE_TITLE.to_string(),
                            status: InitActionStatus::Failed,
                            message: format!("failed to create Backlog Issue: {err}"),
                        });
                    }
                }
            }
        }
        Err(err) => {
            ok = false;
            items.push(InitItemReport {
                category: "backlog_issue".to_string(),
                status: InitActionStatus::Failed,
                message: format!("failed to query Backlog Issue for '{target}': {err}"),
                target,
            });
        }
    }

    (ok, items)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gh::{GhCommandOutput, GhError};
    use fabrica_core::secret::SecretRedactor;
    use std::collections::VecDeque;
    use std::path::Path;
    use std::sync::Mutex;

    struct QueueGhExecutor {
        responses: Mutex<VecDeque<GhCommandOutput>>,
        calls: Mutex<Vec<Vec<String>>>,
    }

    impl QueueGhExecutor {
        fn new(responses: Vec<GhCommandOutput>) -> Self {
            Self {
                responses: Mutex::new(responses.into()),
                calls: Mutex::new(Vec::new()),
            }
        }
    }

    impl GhExecutor for QueueGhExecutor {
        fn exec(
            &self,
            args: &[String],
            _cwd: Option<&Path>,
            _env_overrides: &[(String, String)],
            _env_removals: &[String],
        ) -> impl std::future::Future<Output = Result<GhCommandOutput, GhError>> + Send {
            self.calls.lock().unwrap().push(args.to_vec());
            let next = self
                .responses
                .lock()
                .unwrap()
                .pop_front()
                .expect("queued response");
            std::future::ready(Ok(next))
        }
    }

    fn http_ok(body: &str) -> GhCommandOutput {
        GhCommandOutput {
            status_code: 0,
            stdout: format!("HTTP/2.0 200 OK\r\nDate: Thu, 10 Dec 2026 21:00:00 GMT\r\n\r\n{body}"),
            stderr: String::new(),
        }
    }

    #[tokio::test]
    async fn dry_run_plans_missing_labels_and_backlog_without_mutating() {
        let mock = QueueGhExecutor::new(vec![
            http_ok(r#"{"default_branch":"main","has_issues":true}"#),
            http_ok(r#"[{"name":"fabrica:backlog"},{"name":"needs-triage"}]"#),
            http_ok("[]"),
        ]);
        let gh = GhClient::with_executor(mock, None, SecretRedactor::new()).without_sleep();

        let (ok, items) =
            provision_github_repository(&gh, "acme/demo", true, &BacklogConfig::default()).await;
        assert!(ok);
        assert_eq!(
            gh.executor_calls_len_for_test(&items),
            ADR_0002_LABELS.len() + 1
        );
        assert_eq!(
            items
                .iter()
                .filter(|i| i.category == "label" && i.status == InitActionStatus::AlreadyExists)
                .count(),
            2
        );
        assert_eq!(
            items
                .iter()
                .filter(|i| i.category == "label" && i.status == InitActionStatus::WouldCreate)
                .count(),
            ADR_0002_LABELS.len() - 2
        );
        assert!(items.iter().any(|i| {
            i.category == "backlog_issue" && i.status == InitActionStatus::WouldCreate
        }));
    }

    trait TestLenExt {
        fn executor_calls_len_for_test(&self, items: &[InitItemReport]) -> usize;
    }

    impl TestLenExt for GhClient<QueueGhExecutor> {
        fn executor_calls_len_for_test(&self, items: &[InitItemReport]) -> usize {
            items.len()
        }
    }

    #[tokio::test]
    async fn live_init_creates_missing_labels_and_creates_and_pins_backlog_idempotently() {
        let mock = QueueGhExecutor::new(vec![
            // verify_repo_issues_enabled
            http_ok(r#"{"default_branch":"main","has_issues":true}"#),
            // list_labels (missing `needs-decomposition` and `blocked`)
            http_ok(
                r#"[{"name":"fabrica:backlog"},{"name":"needs-review"},{"name":"needs-clarification"},{"name":"needs-human"},{"name":"needs-triage"},{"name":"require-human-merge"}]"#,
            ),
            http_ok(r#"{"name":"needs-decomposition"}"#),
            // create_label("blocked")
            http_ok(r#"{"name":"blocked"}"#),
            // list_open_issues_by_label("fabrica:backlog") -> empty
            http_ok("[]"),
            // create_issue("Backlog")
            http_ok(r#"{"number":1,"html_url":"https://github.com/acme/demo/issues/1"}"#),
            // pin_issue(1)
            GhCommandOutput {
                status_code: 0,
                stdout: String::new(),
                stderr: String::new(),
            },
        ]);
        let gh = GhClient::with_executor(mock, None, SecretRedactor::new()).without_sleep();

        let (ok, items) =
            provision_github_repository(&gh, "acme/demo", false, &BacklogConfig::default()).await;
        assert!(ok);
        assert!(items.iter().any(|i| {
            i.category == "label"
                && i.target == "needs-decomposition"
                && i.status == InitActionStatus::Created
        }));
        assert!(items.iter().any(|i| {
            i.category == "label" && i.target == "blocked" && i.status == InitActionStatus::Created
        }));
        assert!(items.iter().any(|i| {
            i.category == "backlog_issue"
                && i.target == "#1"
                && i.status == InitActionStatus::Created
        }));
        assert!(items.iter().any(|i| {
            i.category == "backlog_pin" && i.target == "#1" && i.status == InitActionStatus::Updated
        }));
    }

    #[tokio::test]
    async fn fails_fast_on_duplicate_open_backlog_issues() {
        let mock = QueueGhExecutor::new(vec![
            http_ok(r#"{"default_branch":"main","has_issues":true}"#),
            http_ok(
                r#"[{"name":"fabrica:backlog"},{"name":"needs-review"},{"name":"needs-clarification"},{"name":"needs-human"},{"name":"needs-triage"},{"name":"require-human-merge"},{"name":"blocked"}]"#,
            ),
            http_ok(
                r#"[{"number":1,"title":"Backlog","state":"open","labels":[],"assignees":[]},{"number":2,"title":"Backlog 2","state":"open","labels":[],"assignees":[]}]"#,
            ),
        ]);
        let gh = GhClient::with_executor(mock, None, SecretRedactor::new()).without_sleep();

        let (ok, items) =
            provision_github_repository(&gh, "acme/demo", true, &BacklogConfig::default()).await;
        assert!(!ok);
        assert!(items.iter().any(|i| {
            i.category == "backlog_issue"
                && i.status == InitActionStatus::Failed
                && i.message.contains("found 2 open issues")
        }));
    }
}
