//! Bounded, one-shot evidence for the Markdown backlog capacity report.

use super::pending::{PR_FIELDS, issue_state, nodes, parse_pr, text};
use super::{
    CLOSING_ISSUES_FIELD, GhClient, GhError, GhExecutor, ISSUE_STATE_BATCH_CHUNK_SIZE,
    queryable_issue_number,
};
use fabrica_core::agent::{AgentIssue, AgentPullRequest, extract_pr_linked_issues};
use fabrica_core::backlog::{
    BacklogDocument, DependencySource, LiveIssueState, parse_backlog_document,
};
use fabrica_core::config::{BacklogBackend, FabricaConfig};
use fabrica_core::delivery::NativeFields;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

mod report;
pub use report::CapacityReport;

const MAX_BATCHES: usize = 12;
const NATIVE: &str = "blockedBy(first: 100) {
    totalCount pageInfo { hasNextPage }
    nodes { number state stateReason repository { nameWithOwner } }
}";

struct Inventory {
    prs: Vec<AgentPullRequest>,
    links: BTreeMap<u64, Vec<usize>>,
    merge: BTreeMap<u64, &'static str>,
    default_branch: String,
}

#[derive(Default)]
struct Graph {
    states: BTreeMap<u64, LiveIssueState>,
    issues: BTreeMap<u64, AgentIssue>,
    edges: BTreeMap<u64, Vec<u64>>,
    external: BTreeMap<u64, Vec<(String, LiveIssueState)>>,
    native_states: BTreeMap<u64, LiveIssueState>,
}

fn number(node: &Value) -> Result<u64, GhError> {
    node["number"]
        .as_u64()
        .filter(|n| *n > 0)
        .ok_or_else(|| GhError::Json("missing issue or PR number".into()))
}

impl<E: GhExecutor> GhClient<E> {
    /// No lease, reconciliation, runner state, or write-capable workflow is started.
    pub async fn backlog_capacity(
        &self,
        repo: &str,
        backlog: u64,
        config: &FabricaConfig,
        window: u8,
    ) -> Result<CapacityReport, GhError> {
        if config.backlog.backend != BacklogBackend::Issue || !(1..=100).contains(&window) {
            return Err(GhError::DependencyGraph(
                "capacity requires backlog.backend: issue and a window of 1..=100".into(),
            ));
        }
        let (queue, _) = self.get_issue_uncached(repo, backlog).await?;
        if queue.number != backlog
            || queue.pull_request.is_some()
            || !queue.state.eq_ignore_ascii_case("open")
        {
            return Err(GhError::Json(format!(
                "expected open Backlog Issue #{backlog}"
            )));
        }
        let doc = parse_backlog_document(queue.body.as_deref().unwrap_or_default(), Some(repo))
            .map_err(|e| GhError::DependencyGraph(e.to_string()))?;
        let mut warnings = Vec::new();
        let mut source = config.backlog.dependency_source;
        if source != DependencySource::Table
            && !self.probe_work_graph_capabilities(repo).await?.blocked_by
        {
            if source == DependencySource::Native {
                return Err(GhError::DependencyGraph(
                    "native blockedBy is unavailable".into(),
                ));
            }
            warnings.push("blockedBy unsupported; using Tier 3 table fallback".into());
            source = DependencySource::Table;
        }
        let inventory = match self.capacity_inventory(repo, backlog, config).await {
            Ok(prs) => Some(prs),
            Err(e) => {
                warnings.push(format!("open PR inventory incomplete: {e}"));
                None
            }
        };
        let mut graph = Graph::default();
        if let Err(e) = self
            .capacity_graph(repo, &doc, window, source, &mut graph)
            .await
        {
            warnings.push(format!("issue or dependency evidence incomplete: {e}"));
            // An unread edge can close a hybrid cycle even through a completed issue.
            graph.issues.clear();
        }
        Ok(report::build(
            repo,
            backlog,
            &doc,
            window,
            config.limits.max_active_backlog_items,
            source,
            inventory.as_ref(),
            &graph,
            warnings,
        ))
    }

    async fn capacity_inventory(
        &self,
        repo: &str,
        backlog: u64,
        config: &FabricaConfig,
    ) -> Result<Inventory, GhError> {
        let query = format!(
            "query CapacityPRs($owner: String!, $name: String!) {{
            repository(owner: $owner, name: $name) {{
                nameWithOwner defaultBranchRef {{ name }}
                pullRequests(first: 100, states: [OPEN]) {{
                    totalCount pageInfo {{ hasNextPage }}
                    nodes {{ {PR_FIELDS} {CLOSING_ISSUES_FIELD} mergeable mergeStateStatus }}
                }}
            }}
        }}"
        );
        let data = self.repository_query(repo, &query, json!({})).await?;
        let page = &data["pullRequests"];
        if page["pageInfo"]["hasNextPage"] != false {
            return Err(GhError::Pagination(
                "truncated open PR list (limit 100)".into(),
            ));
        }
        let mut inventory = Inventory {
            prs: vec![],
            links: BTreeMap::new(),
            merge: BTreeMap::new(),
            default_branch: text(&data["defaultBranchRef"]["name"])?,
        };
        let mut policy = config.trusted_actor_policy("");
        for node in nodes(page, "totalCount")? {
            let n = number(node)?;
            let pr = parse_pr(node, repo, n, NativeFields::None)?.pr;
            if pr.state != "OPEN" || inventory.merge.contains_key(&n) {
                return Err(GhError::Json(format!("inconsistent open PR #{n}")));
            }
            let actor = pr.author_marker_actor();
            if pr.is_fork
                && pr.body.contains("fabrica:")
                && actor.is_explicit_non_bot_user()
                && !policy.is_in_trusted_pool(&actor.login)
                && self.user_has_write_permission(repo, &actor.login).await?
            {
                policy = policy.with_write_authorized_logins([actor.login]);
            }
            for issue in extract_pr_linked_issues(&pr, repo, Some(backlog), &policy) {
                inventory
                    .links
                    .entry(issue)
                    .or_default()
                    .push(inventory.prs.len());
            }
            let status = match (
                node["mergeable"].as_str(),
                node["mergeStateStatus"].as_str(),
            ) {
                (Some("CONFLICTING"), Some("DIRTY")) => "conflict",
                (Some("MERGEABLE"), Some("BEHIND")) => "behind",
                (Some("MERGEABLE"), Some("CLEAN" | "HAS_HOOKS")) => "clean",
                (Some("MERGEABLE"), Some("BLOCKED")) => "blocked",
                _ => "unknown",
            };
            inventory.merge.insert(n, status);
            inventory.prs.push(pr);
        }
        Ok(inventory)
    }

    async fn capacity_graph(
        &self,
        repo: &str,
        doc: &BacklogDocument,
        window: u8,
        source: DependencySource,
        graph: &mut Graph,
    ) -> Result<(), GhError> {
        let table = if source == DependencySource::Native {
            BTreeMap::new()
        } else {
            doc.prerequisite_edges()
        };
        let native = if source == DependencySource::Table {
            ""
        } else {
            NATIVE
        };
        let mut pending: BTreeSet<_> = doc
            .rows
            .iter()
            .take(usize::from(window))
            .filter_map(|r| r.as_valid().map(|v| v.issue_number))
            .collect();
        for _ in 0..MAX_BATCHES {
            if pending.is_empty() {
                break;
            }
            let batch: Vec<_> = pending
                .iter()
                .take(ISSUE_STATE_BATCH_CHUNK_SIZE)
                .map(|&n| (n, queryable_issue_number(n).then(|| format!("i{n}"))))
                .collect();
            let mut query = String::from(
                "query CapacityIssues($owner: String!, $name: String!) {
                repository(owner: $owner, name: $name) { nameWithOwner\n",
            );
            let mut aliases = Vec::new();
            for (n, alias) in &batch {
                let Some(alias) = alias else { continue };
                aliases.push(alias.as_str());
                let _ = writeln!(
                    query,
                    "{alias}: issueOrPullRequest(number: {n}) {{
                    __typename ... on Issue {{ number state stateReason
                    labels(first: 100) {{ totalCount nodes {{ name }} }}
                    assignees(first: 100) {{ totalCount nodes {{ login }} }} {native} }} }}"
                );
            }
            query.push_str("} }");
            let data = if aliases.is_empty() {
                Value::Null
            } else {
                self.repository_query_with_optional_issues(repo, &query, json!({}), &aliases)
                    .await?
            };
            for (n, alias) in batch {
                pending.remove(&n);
                let node = match alias {
                    None => &Value::Null,
                    Some(alias) => data
                        .get(alias)
                        .ok_or_else(|| GhError::Json(format!("missing alias for #{n}")))?,
                };
                let mut deps: BTreeSet<_> = table.get(&n).into_iter().flatten().copied().collect();
                let state = match node["__typename"].as_str() {
                    _ if node.is_null() => LiveIssueState::Missing,
                    Some("PullRequest") => LiveIssueState::PullRequest,
                    Some("Issue") if number(node)? == n => {
                        let state = issue_state(node)?;
                        if state == LiveIssueState::Open {
                            graph.issues.insert(n, open_issue(n, node)?);
                        }
                        if source != DependencySource::Table {
                            graph.add_native(repo, n, &node["blockedBy"], &mut deps)?;
                        }
                        state
                    }
                    _ => return Err(GhError::Json(format!("unexpected issue for #{n}"))),
                };
                graph.states.insert(n, state);
                pending.extend(
                    deps.iter()
                        .filter(|d| !graph.states.contains_key(d))
                        .copied(),
                );
                graph.edges.insert(n, deps.into_iter().collect());
            }
        }
        if !pending.is_empty() {
            return Err(GhError::DependencyGraph(format!(
                "truncated after {MAX_BATCHES} issue batches"
            )));
        }
        for (n, state) in &graph.native_states {
            if graph.states.get(n) != Some(state) {
                return Err(GhError::DependencyGraph(format!(
                    "stale native blocker #{n}"
                )));
            }
        }
        Ok(())
    }
}

impl Graph {
    fn add_native(
        &mut self,
        repo: &str,
        n: u64,
        page: &Value,
        deps: &mut BTreeSet<u64>,
    ) -> Result<(), GhError> {
        if page["pageInfo"]["hasNextPage"] != false {
            return Err(GhError::Pagination(format!("truncated blockedBy for #{n}")));
        }
        for blocker in nodes(page, "totalCount")? {
            let target = text(&blocker["repository"]["nameWithOwner"])?;
            let id = number(blocker)?;
            let state = issue_state(blocker)?;
            if target.eq_ignore_ascii_case(repo) {
                deps.insert(id);
                if self
                    .native_states
                    .insert(id, state.clone())
                    .is_some_and(|old| old != state)
                {
                    return Err(GhError::DependencyGraph(format!(
                        "stale native blocker #{id}"
                    )));
                }
            } else {
                self.external
                    .entry(n)
                    .or_default()
                    .push((format!("{target}#{id}"), state));
            }
        }
        Ok(())
    }
}

fn open_issue(number: u64, node: &Value) -> Result<AgentIssue, GhError> {
    Ok(AgentIssue {
        number,
        state: "OPEN".into(),
        is_pull_request: false,
        labels: nodes(&node["labels"], "totalCount")?
            .iter()
            .map(|l| text(&l["name"]))
            .collect::<Result<_, _>>()?,
        assignees: nodes(&node["assignees"], "totalCount")?
            .iter()
            .map(|a| text(&a["login"]))
            .collect::<Result<_, _>>()?,
        title: String::new(),
        body: String::new(),
        author: None,
        author_user_type: None,
        created_at: None,
        database_id: None,
        issue_type: None,
        state_reason: None,
    })
}
