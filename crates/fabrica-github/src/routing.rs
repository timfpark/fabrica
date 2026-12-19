use crate::gh::{GhClient, GhError, GhExecutor};
use fabrica_core::routing::{HumanOwnerResolution, resolve_human_owner};

/// Resolves the human owner for an issue via live GitHub queries following ADR 0002 Section 2:
/// `issue.author` -> human who removed `needs-triage` in timeline -> central Backlog Issue creator
/// -> unassigned under `needs-*` label.
pub async fn resolve_issue_human_owner<E: GhExecutor>(
    gh: &GhClient<E>,
    repo: &str,
    issue_number: u64,
    backlog_issue_number: Option<u64>,
    agent_logins: &[String],
) -> Result<HumanOwnerResolution, GhError> {
    let issue = gh.get_issue(repo, issue_number).await?;
    let issue_author = issue.author();

    if issue_author
        .as_ref()
        .is_some_and(|actor| actor.is_human(agent_logins))
    {
        return Ok(resolve_human_owner(
            issue_author.as_ref(),
            &[],
            None,
            agent_logins,
        ));
    }

    let unlabel_events = gh.get_issue_unlabel_events(repo, issue_number).await?;
    let preliminary =
        resolve_human_owner(issue_author.as_ref(), &unlabel_events, None, agent_logins);
    if preliminary.assignee.is_some() {
        return Ok(preliminary);
    }

    let Some(backlog_issue_number) = backlog_issue_number else {
        return Ok(preliminary);
    };

    let backlog_issue = gh.get_issue(repo, backlog_issue_number).await?;
    let backlog_creator = backlog_issue.author();
    Ok(resolve_human_owner(
        issue_author.as_ref(),
        &unlabel_events,
        backlog_creator.as_ref(),
        agent_logins,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gh::{GhCommandOutput, GhExecutor};
    use fabrica_core::routing::HumanOwnerSource;
    use fabrica_core::secret::SecretRedactor;
    use std::collections::VecDeque;
    use std::path::Path;
    use std::sync::Mutex;

    struct QueueExecutor(Mutex<VecDeque<GhCommandOutput>>);

    impl GhExecutor for QueueExecutor {
        fn exec(
            &self,
            _args: &[String],
            _cwd: Option<&Path>,
            _env_overrides: &[(String, String)],
            _env_removals: &[String],
        ) -> impl std::future::Future<Output = Result<GhCommandOutput, GhError>> + Send {
            let next = self.0.lock().unwrap().pop_front().expect("queued response");
            std::future::ready(Ok(next))
        }
    }

    fn http_json(body: &str) -> GhCommandOutput {
        GhCommandOutput {
            status_code: 0,
            stdout: format!("HTTP/2.0 200 OK\r\nDate: Thu, 10 Dec 2026 21:00:00 GMT\r\n\r\n{body}"),
            stderr: String::new(),
        }
    }

    #[tokio::test]
    async fn skips_backlog_fetch_when_no_backlog_issue_exists() {
        let executor = QueueExecutor(Mutex::new(VecDeque::from([
            http_json(
                r#"{"number":42,"title":"Followup","state":"open","user":{"login":"agent-alpha[bot]","type":"Bot"},"labels":[],"assignees":[]}"#,
            ),
            http_json("[]"),
        ])));
        let gh = GhClient::with_executor(executor, None, SecretRedactor::new()).without_sleep();

        let res = resolve_issue_human_owner(&gh, "example-org/example-repo", 42, None, &[])
            .await
            .unwrap();
        assert_eq!(res.assignee, None);
        assert_eq!(res.source, HumanOwnerSource::UnassignedFallback);
    }

    #[tokio::test]
    async fn resolves_via_timeline_and_backlog_creator_over_gh_client() {
        let executor = QueueExecutor(Mutex::new(VecDeque::from([
            // Issue #42 authored by synthetic agent-alpha
            http_json(
                r#"{"number":42,"title":"Followup","state":"open","user":{"login":"agent-alpha","type":"User"},"labels":[],"assignees":[]}"#,
            ),
            // Timeline has no human removing needs-triage
            http_json(
                r#"[{"event":"unlabeled","actor":{"login":"agent-beta","type":"User"},"label":{"name":"needs-triage"}}]"#,
            ),
            // Backlog issue #1 created by synthetic human maintainer-carol
            http_json(
                r#"{"number":1,"title":"Backlog","state":"open","user":{"login":"maintainer-carol","type":"User"},"labels":[],"assignees":[]}"#,
            ),
        ])));
        let gh = GhClient::with_executor(executor, None, SecretRedactor::new()).without_sleep();
        let agents = vec!["agent-alpha".to_string(), "agent-beta".to_string()];

        let res = resolve_issue_human_owner(&gh, "example-org/example-repo", 42, Some(1), &agents)
            .await
            .unwrap();
        assert_eq!(res.assignee.as_deref(), Some("maintainer-carol"));
        assert_eq!(res.source, HumanOwnerSource::BacklogCreator);
    }
}
