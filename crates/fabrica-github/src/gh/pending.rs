//! Uncached ADR 0023 recovery. Neither discovery nor native request state proves delivery.

use super::{
    CLOSING_ISSUES_FIELD, GhClient, GhError, GhExecutor, GraphqlActor, GraphqlPageInfo,
    GraphqlResponse, RequestPolicy, parse_closing_issues,
};
use chrono::{DateTime, Utc};
use fabrica_core::agent::{AgentPullRequest, LABEL_PENDING};
use fabrica_core::attempt::is_valid_sha40;
use fabrica_core::backlog::{IssueStateReason, LiveIssueState};
use fabrica_core::config::MergeStrategy;
use fabrica_core::delivery::{
    AutoMergeRequest, DeliveryBranch, DeliveryCursor, DeliveryEvent, DeliveryEventKind,
    DeliveryIssue, DeliveryMerge, DeliveryPage, DeliveryPr, DeliveryScan, IssueReopen,
    NativeFields, QueueEntry, RequestState, Withdrawal,
};
use fabrica_core::marker::{ActorUserType, MarkerActor};
use serde_json::{Value, json};
use std::collections::HashSet;

const DISCOVERY: &str = r"query DeliveryPage($owner: String!, $name: String!, $after: String,
    $states: [PullRequestState!]!, $labels: [String!]) {
  repository(owner: $owner, name: $name) {
    nameWithOwner
    pullRequests(first: 100, after: $after, states: $states, labels: $labels,
                 orderBy: {field: CREATED_AT, direction: ASC}) {
      totalCount pageInfo { hasNextPage endCursor }
      nodes { number state author { __typename login } }
    }
  }
}";

const BRANCH: &str = r"query DeliveryBranch($owner: String!, $name: String!, $ref: String!, $oid: GitObjectID!) {
  repository(owner: $owner, name: $name) {
    nameWithOwner
    ref(qualifiedName: $ref) { prefix name target { oid } }
    object(oid: $oid) { ... on Commit { oid parents(first: 100) { totalCount nodes { oid } } } }
  }
}";

const ISSUE: &str = r"query DeliveryIssue($owner: String!, $name: String!, $number: Int!) {
  repository(owner: $owner, name: $name) {
    nameWithOwner
    issue(number: $number) {
      number state stateReason
      timelineItems(last: 1, itemTypes: [REOPENED_EVENT]) {
        pageCount pageInfo { hasNextPage }
        nodes { ... on ReopenedEvent { id createdAt } }
      }
    }
  }
}";

const AUTO: &str = "autoMergeRequest { enabledAt enabledBy { __typename login } mergeMethod }";
const QUEUE: &str = "mergeQueueEntry {
  id state enqueuedAt enqueuer { __typename login } mergeQueue { id }
  baseCommit { oid } headCommit { oid }
}";

pub(super) const PR_FIELDS: &str = "
    id number state title body createdAt isDraft author { __typename login }
    headRepository { nameWithOwner } headRefName headRefOid baseRefName baseRefOid
    labels(first: 100) { totalCount nodes { name } }
    assignees(first: 100) { totalCount nodes { login } }
    merged mergedAt mergeCommit { oid }
";

fn pr_query(fields: NativeFields) -> String {
    let mut query = String::from("query DeliveryPr($owner: String!, $name: String!, $number: Int!");
    if fields != NativeFields::None {
        query.push_str(", $after: String");
    }
    query.push_str(
        ") {
      repository(owner: $owner, name: $name) {
        nameWithOwner
        pullRequest(number: $number) {
    ",
    );
    query.push_str(PR_FIELDS);
    query.push_str(CLOSING_ISSUES_FIELD);
    if fields != NativeFields::None {
        query.push_str(AUTO);
        if fields == NativeFields::All {
            query.push_str(QUEUE);
        }
        query.push_str("timelineItems(first: 100, after: $after, itemTypes: [
          AUTO_MERGE_ENABLED_EVENT AUTO_REBASE_ENABLED_EVENT AUTO_SQUASH_ENABLED_EVENT AUTO_MERGE_DISABLED_EVENT");
        if fields == NativeFields::All {
            query.push_str(" ADDED_TO_MERGE_QUEUE_EVENT REMOVED_FROM_MERGE_QUEUE_EVENT");
        }
        query.push_str("]) {
          updatedAt pageCount pageInfo { hasNextPage endCursor }
          nodes {
            __typename
            ... on AutoMergeEnabledEvent { id createdAt actor { __typename login } }
            ... on AutoRebaseEnabledEvent { id createdAt actor { __typename login } }
            ... on AutoSquashEnabledEvent { id createdAt actor { __typename login } }
            ... on AutoMergeDisabledEvent { id createdAt actor { __typename login } reason reasonCode }
        ");
        if fields == NativeFields::All {
            query.push_str("
              ... on AddedToMergeQueueEvent { id createdAt actor { __typename login } mergeQueue { id } }
              ... on RemovedFromMergeQueueEvent {
                id createdAt actor { __typename login } mergeQueue { id } reason beforeCommit { oid }
              }
            ");
        }
        query.push_str("} }");
    }
    query.push_str("} } }");
    query
}

fn incomplete() -> GhError {
    GhError::Json("incomplete or contradictory delivery evidence".into())
}

pub(super) fn text(value: &Value) -> Result<String, GhError> {
    value
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned)
        .ok_or_else(incomplete)
}

fn sha(value: &Value) -> Result<String, GhError> {
    value
        .as_str()
        .filter(|s| is_valid_sha40(s))
        .map(str::to_owned)
        .ok_or_else(incomplete)
}

fn time(value: &Value) -> Result<DateTime<Utc>, GhError> {
    text(value)?.parse().map_err(|_| incomplete())
}

// Value indexing alone would turn a missing selection into an authoritative null.
fn nullable<T>(
    node: &Value,
    key: &str,
    parse: impl FnOnce(&Value) -> Result<T, GhError>,
) -> Result<Option<T>, GhError> {
    match node.get(key).ok_or_else(incomplete)? {
        Value::Null => Ok(None),
        value => parse(value).map(Some),
    }
}

fn actor(value: &Value) -> Result<MarkerActor, GhError> {
    let actor: GraphqlActor = serde_json::from_value(value.clone()).map_err(|_| incomplete())?;
    let kind = ActorUserType::from_github_str(actor.typename.as_deref().ok_or_else(incomplete)?);
    if actor.login.trim().is_empty() || kind == ActorUserType::Unknown {
        return Err(incomplete());
    }
    Ok(MarkerActor::new(actor.into_login()).with_user_type(kind))
}

pub(super) fn nodes<'a>(connection: &'a Value, count: &str) -> Result<&'a [Value], GhError> {
    let items = connection["nodes"].as_array().ok_or_else(incomplete)?;
    if items.len() > 100 || connection[count] != items.len() {
        return Err(GhError::Pagination("incomplete delivery connection".into()));
    }
    Ok(items)
}

impl<E: GhExecutor> GhClient<E> {
    pub(crate) async fn record_delivery_comment(
        &self,
        repo: &str,
        number: u64,
        body: &str,
    ) -> Result<Option<std::num::NonZeroU64>, GhError> {
        let path = format!("/repos/{repo}/issues/{number}/comments");
        let response = self
            .request(
                "POST",
                &path,
                Some(&json!({"body":body})),
                false,
                RequestPolicy::SingleAttempt,
            )
            .await?;
        let value: Value = serde_json::from_str(&response.body).map_err(|_| incomplete())?;
        Ok(value["id"].as_u64().and_then(std::num::NonZeroU64::new))
    }

    pub(crate) async fn withdraw_delivery(
        &self,
        node_id: &str,
        action: Withdrawal,
    ) -> Result<(), GhError> {
        if node_id.trim().is_empty() {
            return Err(incomplete());
        }
        let field = match action {
            Withdrawal::DisableAutoMerge => "disablePullRequestAutoMerge",
            Withdrawal::Dequeue => "dequeuePullRequest",
        };
        let query = format!(
            "mutation($id: ID!) {{ {field}(input: {{ pullRequestId: $id }}) {{ pullRequest {{ id }} }} }}"
        );
        let payload = json!({"query":query,"variables":{"id":node_id}});
        let response = self
            .request(
                "POST",
                "/graphql",
                Some(&payload),
                false,
                RequestPolicy::SingleAttempt,
            )
            .await?;
        let result: GraphqlResponse =
            serde_json::from_str(&response.body).map_err(|_| incomplete())?;
        if !result.errors.is_empty() {
            return Err(self.graphql_error(&result.errors, field));
        }
        if result.data[field]["pullRequest"]["id"] != node_id {
            return Err(incomplete());
        }
        Ok(())
    }

    pub(super) async fn repository_query(
        &self,
        repo: &str,
        query: &str,
        variables: Value,
    ) -> Result<Value, GhError> {
        self.repository_query_with_optional_issues(repo, query, variables, &[])
            .await
    }

    pub(super) async fn repository_query_with_optional_issues(
        &self,
        repo: &str,
        query: &str,
        mut variables: Value,
        issue_aliases: &[&str],
    ) -> Result<Value, GhError> {
        let (owner, name) = repo.split_once('/').ok_or_else(incomplete)?;
        variables["owner"] = json!(owner);
        variables["name"] = json!(name);
        let payload = json!({"query":query, "variables":variables});
        let raw = self
            .request(
                "POST",
                "/graphql",
                Some(&payload),
                false,
                RequestPolicy::SingleAttempt,
            )
            .await?;
        let mut response: GraphqlResponse =
            serde_json::from_str(&raw.body).map_err(|_| incomplete())?;
        if response.is_rate_limited() {
            return Err(GhError::ApiStatus {
                status_code: 429,
                message: "delivery read rate limited".into(),
            });
        }
        response.errors.retain(|error| {
            !error.missing_repository_alias().is_some_and(|alias| {
                issue_aliases.contains(&alias)
                    && response.data["repository"]
                        .get(alias)
                        .is_some_and(Value::is_null)
            })
        });
        if !response.errors.is_empty() {
            return Err(self.graphql_error(&response.errors, "delivery read"));
        }
        let repository = response.data.get_mut("repository").ok_or_else(incomplete)?;
        if !text(&repository["nameWithOwner"])?.eq_ignore_ascii_case(repo) {
            return Err(incomplete());
        }
        Ok(repository.take())
    }

    pub(crate) async fn delivery_page(
        &self,
        repo: &str,
        author: &str,
        scan: DeliveryScan,
        cursor: Option<&DeliveryCursor>,
    ) -> Result<DeliveryPage, GhError> {
        if author.trim().is_empty()
            || cursor.is_some_and(|c| {
                !c.repo.eq_ignore_ascii_case(repo)
                    || !c.author.eq_ignore_ascii_case(author)
                    || c.scan != scan
                    || c.after.trim().is_empty()
                    || c.scanned >= c.total
            })
        {
            return Err(incomplete());
        }
        let (states, labels) = match scan {
            DeliveryScan::Pending => (json!(["OPEN", "CLOSED", "MERGED"]), json!([LABEL_PENDING])),
            DeliveryScan::Open => (json!(["OPEN"]), Value::Null),
        };
        let data = self
            .repository_query(
                repo,
                DISCOVERY,
                json!({
                    "after":cursor.map(|c| &c.after), "states":states, "labels":labels
                }),
            )
            .await?;
        let page = &data["pullRequests"];
        let items = page["nodes"].as_array().ok_or_else(incomplete)?;
        let total = page["totalCount"]
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(incomplete)?;
        let scanned = cursor
            .map_or(0, |c| c.scanned)
            .checked_add(items.len())
            .ok_or_else(incomplete)?;
        let info: GraphqlPageInfo =
            serde_json::from_value(page["pageInfo"].clone()).map_err(|_| incomplete())?;
        if items.len() > 100
            || scanned > total
            || info.has_next_page != (scanned < total)
            || cursor.is_some_and(|c| c.total != total)
            || (info.has_next_page && items.is_empty())
        {
            return Err(GhError::Pagination(
                "incomplete or changing delivery scan".into(),
            ));
        }
        if !items.is_empty()
            && info
                .end_cursor
                .as_ref()
                .is_none_or(|s| s.trim().is_empty() || cursor.is_some_and(|c| c.after == *s))
        {
            return Err(GhError::Pagination(
                "missing or repeated delivery cursor".into(),
            ));
        }
        let next = info
            .end_cursor
            .filter(|_| info.has_next_page)
            .map(|after| DeliveryCursor {
                repo: repo.to_owned(),
                author: author.to_owned(),
                scan,
                after,
                scanned,
                total,
            });
        let mut numbers = Vec::new();
        for item in items {
            let number = item["number"]
                .as_u64()
                .filter(|n| *n > 0)
                .ok_or_else(incomplete)?;
            if !states
                .as_array()
                .is_some_and(|s| s.contains(&item["state"]))
            {
                return Err(incomplete());
            }
            if nullable(item, "author", actor)?
                .is_some_and(|a| a.login.eq_ignore_ascii_case(author))
            {
                numbers.push(number);
            }
        }
        Ok(DeliveryPage { numbers, next })
    }

    pub(crate) async fn delivery_pr(
        &self,
        repo: &str,
        number: u64,
        fields: NativeFields,
    ) -> Result<DeliveryPr, GhError> {
        let query = pr_query(fields);
        let mut variables = json!({"number":number});
        let mut cursors = HashSet::new();
        let mut ids = HashSet::new();
        let mut events: Vec<DeliveryEvent> = Vec::new();
        let mut snapshot: Option<(DeliveryPr, DateTime<Utc>)> = None;
        loop {
            let data = self
                .repository_query(repo, &query, variables.clone())
                .await?;
            let pr = &data["pullRequest"];
            let mut current = parse_pr(pr, repo, number, fields)?;
            if fields == NativeFields::None {
                return Ok(current);
            }
            let history = &pr["timelineItems"];
            let updated_at = time(&history["updatedAt"])?;
            if snapshot
                .as_ref()
                .is_some_and(|(prior, at)| prior != &current || *at != updated_at)
            {
                return Err(GhError::Pagination(
                    "delivery PR changed during pagination".into(),
                ));
            }
            let page = nodes(history, "pageCount")?;
            let info: GraphqlPageInfo =
                serde_json::from_value(history["pageInfo"].clone()).map_err(|_| incomplete())?;
            if page.is_empty() && (info.has_next_page || snapshot.is_some()) {
                return Err(incomplete());
            }
            for node in page {
                let event = parse_event(node, fields)?;
                if !ids.insert(event.id.clone())
                    || events.last().is_some_and(|last| last.at > event.at)
                {
                    return Err(incomplete());
                }
                events.push(event);
            }
            let Some(cursor) =
                info.next_cursor("delivery timeline", &mut cursors, self.max_pagination_pages)?
            else {
                current.events = events;
                return Ok(current);
            };
            variables["after"] = json!(cursor);
            snapshot = Some((current, updated_at));
        }
    }

    pub(crate) async fn delivery_branch(
        &self,
        repo: &str,
        branch: &str,
        commit: &str,
    ) -> Result<DeliveryBranch, GhError> {
        if branch.is_empty() || !is_valid_sha40(commit) {
            return Err(incomplete());
        }
        let data = self
            .repository_query(
                repo,
                BRANCH,
                json!({
                    "ref":format!("refs/heads/{branch}"),"oid":commit
                }),
            )
            .await?;
        let object = &data["object"];
        if object["oid"] != commit {
            return Err(incomplete());
        }
        let tip = nullable(&data, "ref", |r| {
            if r["prefix"] != "refs/heads/" || r["name"] != branch {
                return Err(incomplete());
            }
            sha(&r["target"]["oid"])
        })?;
        let parents = nodes(&object["parents"], "totalCount")?
            .iter()
            .map(|p| sha(&p["oid"]))
            .collect::<Result<_, _>>()?;
        Ok(DeliveryBranch { tip, parents })
    }

    pub(crate) async fn delivery_issue(
        &self,
        repo: &str,
        number: u64,
    ) -> Result<DeliveryIssue, GhError> {
        let data = self
            .repository_query(repo, ISSUE, json!({"number":number}))
            .await?;
        let issue = &data["issue"];
        let history = &issue["timelineItems"];
        if number == 0 || issue["number"] != number || history["pageInfo"]["hasNextPage"] != false {
            return Err(incomplete());
        }
        let state = issue_state(issue)?;
        let last_reopen = match nodes(history, "pageCount")? {
            [] if issue["stateReason"] != "REOPENED" => None,
            [event] => Some(IssueReopen {
                id: text(&event["id"])?,
                at: time(&event["createdAt"])?,
            }),
            _ => return Err(incomplete()),
        };
        Ok(DeliveryIssue { state, last_reopen })
    }
}

pub(super) fn issue_state(issue: &Value) -> Result<LiveIssueState, GhError> {
    let reason = nullable(issue, "stateReason", text)?;
    match issue["state"].as_str() {
        Some("OPEN") if matches!(reason.as_deref(), None | Some("REOPENED")) => {
            Ok(LiveIssueState::Open)
        }
        Some("CLOSED") if reason.as_deref() != Some("REOPENED") => Ok(LiveIssueState::Closed {
            state_reason: IssueStateReason::from_github_str(reason.as_deref()),
        }),
        _ => Err(incomplete()),
    }
}

pub(super) fn parse_pr(
    pr: &Value,
    repo: &str,
    number: u64,
    fields: NativeFields,
) -> Result<DeliveryPr, GhError> {
    if number == 0 || pr["number"] != number {
        return Err(incomplete());
    }
    let author = actor(&pr["author"])?;
    let head_repo = nullable(pr, "headRepository", |r| text(&r["nameWithOwner"]))?;
    let state = text(&pr["state"])?;
    let at = nullable(pr, "mergedAt", time)?;
    let commit = nullable(pr, "mergeCommit", |c| sha(&c["oid"]))?;
    let merged = match (state.as_str(), pr["merged"].as_bool(), at, commit) {
        ("MERGED", Some(true), Some(at), Some(sha)) => Some(DeliveryMerge { at, sha }),
        ("OPEN" | "CLOSED", Some(false), None, None) => None,
        _ => return Err(incomplete()),
    };
    let auto_merge = request(pr, "autoMergeRequest", fields != NativeFields::None, |r| {
        Ok(AutoMergeRequest {
            enabled_at: nullable(r, "enabledAt", time)?,
            enabled_by: nullable(r, "enabledBy", actor)?,
            method: match r["mergeMethod"].as_str() {
                Some("SQUASH") => MergeStrategy::Squash,
                Some("REBASE") => MergeStrategy::Rebase,
                Some("MERGE") => MergeStrategy::Merge,
                _ => return Err(incomplete()),
            },
        })
    })?;
    let queue = request(pr, "mergeQueueEntry", fields == NativeFields::All, |r| {
        Ok(QueueEntry {
            id: text(&r["id"])?,
            state: text(&r["state"])?,
            queue_id: nullable(r, "mergeQueue", |q| text(&q["id"]))?,
            enqueuer: nullable(r, "enqueuer", actor)?,
            enqueued_at: time(&r["enqueuedAt"])?,
            base_sha: nullable(r, "baseCommit", |c| sha(&c["oid"]))?,
            head_sha: nullable(r, "headCommit", |c| sha(&c["oid"]))?,
        })
    })?;
    if state != "OPEN"
        && (matches!(auto_merge, RequestState::Active(_))
            || matches!(queue, RequestState::Active(_)))
    {
        return Err(incomplete());
    }
    Ok(DeliveryPr {
        repo: repo.to_owned(),
        created_at: time(&pr["createdAt"])?,
        pr: AgentPullRequest {
            number,
            node_id: Some(text(&pr["id"])?),
            closing_issues: Some(
                parse_closing_issues(repo, &pr["closingIssuesReferences"])
                    .map_err(|_| incomplete())?,
            ),
            is_draft: pr["isDraft"].as_bool().ok_or_else(incomplete)?,
            title: text(&pr["title"])?,
            body: pr["body"].as_str().ok_or_else(incomplete)?.to_owned(),
            state,
            head_ref: text(&pr["headRefName"])?,
            head_sha: sha(&pr["headRefOid"])?,
            base_ref: text(&pr["baseRefName"])?,
            author: Some(author.login),
            author_user_type: author.user_type,
            is_fork: head_repo
                .as_ref()
                .is_none_or(|h| !h.eq_ignore_ascii_case(repo)),
            labels: nodes(&pr["labels"], "totalCount")?
                .iter()
                .map(|l| text(&l["name"]))
                .collect::<Result<_, _>>()?,
            assignees: nodes(&pr["assignees"], "totalCount")?
                .iter()
                .map(|a| text(&a["login"]))
                .collect::<Result<_, _>>()?,
        },
        head_repo,
        base_sha: sha(&pr["baseRefOid"])?,
        merged,
        auto_merge,
        queue,
        events: Vec::new(),
    })
}

fn request<T>(
    pr: &Value,
    key: &str,
    queried: bool,
    parse: impl FnOnce(&Value) -> Result<T, GhError>,
) -> Result<RequestState<T>, GhError> {
    if !queried {
        return Ok(RequestState::NotQueried);
    }
    Ok(nullable(pr, key, parse)?.map_or(RequestState::Absent, RequestState::Active))
}

fn parse_event(node: &Value, fields: NativeFields) -> Result<DeliveryEvent, GhError> {
    let queue = || nullable(node, "mergeQueue", |q| text(&q["id"]));
    let kind = match node["__typename"].as_str() {
        Some("AutoMergeEnabledEvent") => DeliveryEventKind::Enabled(MergeStrategy::Merge),
        Some("AutoRebaseEnabledEvent") => DeliveryEventKind::Enabled(MergeStrategy::Rebase),
        Some("AutoSquashEnabledEvent") => DeliveryEventKind::Enabled(MergeStrategy::Squash),
        Some("AutoMergeDisabledEvent") => DeliveryEventKind::Disabled {
            reason: nullable(node, "reason", text)?,
            reason_code: nullable(node, "reasonCode", text)?,
        },
        Some("AddedToMergeQueueEvent") if fields == NativeFields::All => {
            DeliveryEventKind::Added { queue_id: queue()? }
        }
        Some("RemovedFromMergeQueueEvent") if fields == NativeFields::All => {
            DeliveryEventKind::Removed {
                queue_id: queue()?,
                before_sha: nullable(node, "beforeCommit", |c| sha(&c["oid"]))?,
                reason: nullable(node, "reason", text)?,
            }
        }
        _ => return Err(incomplete()),
    };
    Ok(DeliveryEvent {
        id: text(&node["id"])?,
        at: time(&node["createdAt"])?,
        actor: nullable(node, "actor", actor)?,
        kind,
    })
}
