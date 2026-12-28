use crate::gh::{
    GhClient, GhExecutor, GraphqlActor, GraphqlResponse, RequestPolicy, parse_closing_issues,
};
use fabrica_core::agent::{
    AgentPortError, AgentPullRequest, DraftEvent, DraftEventKind, LABEL_NEEDS_REVIEW,
    PromotionSnapshot,
};
use fabrica_core::attempt::is_valid_sha40;
use fabrica_core::backlog::parse_backlog_document;
use fabrica_core::convergence::AgentPullRequestDetail;
use fabrica_core::marker::ActorUserType;
use serde_json::{Value, json};

// Keep the last pre-write read and the recovery read each a single request.
const QUERY: &str = r"query($owner: String!, $name: String!, $number: Int!, $backlog: Int!, $bot: Boolean!) {
  repository(owner: $owner, name: $name) {
    defaultBranchRef { name target { oid } }
    backlog: issue(number: $backlog) @include(if: $bot) { number body }
    pullRequest(number: $number) {
      id number title body state isDraft author { __typename login }
      headRefName headRefOid headRepository { nameWithOwner }
      baseRefName baseRef { name target { oid } }
      mergeable mergeStateStatus reviewDecision autoMergeRequest { enabledAt } mergeQueueEntry { id }
      labels(first: 100) { totalCount nodes { name } }
      latestOpinionatedReviews(first: 100) { totalCount nodes { state commit { oid } } }
      closingIssuesReferences(first: 1) {
        totalCount pageInfo { hasNextPage }
        nodes {
          number state repository { nameWithOwner }
          labels(first: 100) { totalCount nodes { name } }
          assignees(first: 100) { totalCount nodes { login } }
        }
      }
      timelineItems(first: 100, itemTypes: [LABELED_EVENT, UNLABELED_EVENT, CONVERT_TO_DRAFT_EVENT, READY_FOR_REVIEW_EVENT]) {
        pageInfo { hasNextPage }
        nodes {
          __typename
          ... on LabeledEvent { id createdAt actor { __typename login } label { name } }
          ... on UnlabeledEvent { id createdAt actor { __typename login } label { name } }
          ... on ConvertToDraftEvent { id createdAt actor { __typename login } }
          ... on ReadyForReviewEvent { id createdAt actor { __typename login } }
        }
      }
    }
  }
}";

pub(super) async fn snapshot<E: GhExecutor>(
    client: &GhClient<E>,
    repo: &str,
    number: u64,
    backlog: Option<u64>,
) -> Result<PromotionSnapshot, AgentPortError> {
    let incomplete = || AgentPortError::GitHub("incomplete promotion evidence".into());
    let (owner, name) = repo.split_once('/').ok_or_else(incomplete)?;
    let payload = json!({"query": QUERY, "variables": {
        "owner": owner, "name": name, "number": number,
        "backlog": backlog.unwrap_or(0), "bot": backlog.is_some()
    }});
    let response = client
        .request(
            "POST",
            "/graphql",
            Some(&payload),
            false,
            RequestPolicy::Observation,
        )
        .await
        .map_err(|e| AgentPortError::GitHub(e.to_string()))?;
    let parsed: GraphqlResponse = serde_json::from_str(&response.body).map_err(|_| incomplete())?;
    if !parsed.errors.is_empty() {
        return Err(AgentPortError::GitHub(
            client
                .graphql_error(&parsed.errors, "promotion snapshot")
                .to_string(),
        ));
    }
    parse(&parsed.data["repository"], repo, backlog).ok_or_else(incomplete)
}

fn nodes(connection: &Value) -> Option<&[Value]> {
    let nodes = connection["nodes"].as_array()?;
    (nodes.len() <= 100 && connection["totalCount"] == nodes.len()).then_some(nodes)
}

fn names(connection: &Value, field: &str) -> Option<Vec<String>> {
    nodes(connection)?
        .iter()
        .map(|node| node[field].as_str().map(str::to_owned))
        .collect()
}

fn history(connection: &Value) -> Option<Vec<DraftEvent>> {
    if connection["pageInfo"]["hasNextPage"] != false {
        return None;
    }
    let mut events = Vec::new();
    // totalCount can include events excluded by itemTypes.
    for node in connection["nodes"].as_array()? {
        let kind = match node["__typename"].as_str()? {
            "ConvertToDraftEvent" => DraftEventKind::Draft,
            "ReadyForReviewEvent" => DraftEventKind::Ready,
            "LabeledEvent" | "UnlabeledEvent" => {
                if !node["label"]["name"]
                    .as_str()?
                    .eq_ignore_ascii_case(LABEL_NEEDS_REVIEW)
                {
                    continue;
                }
                if node["__typename"] == "LabeledEvent" {
                    DraftEventKind::Queued
                } else {
                    DraftEventKind::Withdrawn
                }
            }
            _ => return None,
        };
        let actor: GraphqlActor = serde_json::from_value(node["actor"].clone()).ok()?;
        events.push(DraftEvent {
            id: node["id"].as_str()?.into(),
            actor: actor.into_login(),
            kind,
            at: node["createdAt"].as_str()?.parse().ok()?,
        });
    }
    Some(events)
}

#[cfg(test)]
fn promotion_data(repo: &str) -> Value {
    let bot = json!({"__typename":"Bot","login":"agent-alpha"});
    let backlog = "| # | Work item | Subsystems | Owner | Outcome | Prerequisite |\n\
                           |---|-----------|------------|-------|---------|--------------|\n\
                           | 22 | #22 Change | `agent` | `@agent-alpha[bot]` | PR #2 | None |";
    let base = json!({"name":"main","target":{"oid":"b".repeat(40)}});
    json!({
        "defaultBranchRef": base,
        "backlog":{"number":1,"body":backlog},
        "pullRequest":{
            "number":2, "id":"PR_2", "isDraft":true, "title":"Change", "body":"Closes #22",
            "state":"OPEN", "author":bot, "headRefName":"issue/22-work", "headRefOid":"head",
            "headRepository":{"nameWithOwner":repo}, "baseRefName":"main", "baseRef":base,
            "mergeable":"MERGEABLE", "mergeStateStatus":"DRAFT", "reviewDecision":null,
            "autoMergeRequest":null, "mergeQueueEntry":null,
            "labels":{"totalCount":1,"nodes":[{"name":"needs-review"}]},
            "latestOpinionatedReviews":{"totalCount":0,"nodes":[]},
            "closingIssuesReferences":{"totalCount":1,"pageInfo":{"hasNextPage":false},"nodes":[{
                "number":22, "state":"OPEN", "repository":{"nameWithOwner":repo},
                "labels":{"totalCount":0,"nodes":[]}, "assignees":{"totalCount":0,"nodes":[]}
            }]},
            "timelineItems":{"pageInfo":{"hasNextPage":false},"nodes":[
                {"__typename":"LabeledEvent","label":{"name":"needs-review"},"actor":bot,
                 "id":"queued","createdAt":"2026-12-01T00:00:00Z"},
                {"__typename":"ConvertToDraftEvent","actor":{"__typename":"User","login":"maintainer"},
                 "id":"conversion","createdAt":"2026-12-01T00:01:00Z"}
            ]}
        }
    })
}

#[test]
fn promotion_snapshot_uses_the_live_tip_after_a_clean_default_branch_advance() {
    let repo = "example/demo";
    let mut data = promotion_data(repo);
    data["pullRequest"]["baseRefOid"] = json!("a".repeat(40));
    let snapshot = parse(&data, repo, Some(1)).expect("both live refs point at the new tip");
    assert_eq!(snapshot.base_sha, "b".repeat(40));
}

#[test]
fn promotion_snapshot_requires_matching_live_default_target_evidence() {
    let repo = "example/demo";
    let mut data = promotion_data(repo);
    data["pullRequest"]["baseRefOid"] = json!("b".repeat(40));
    for (path, value) in [
        ("/pullRequest/baseRef", Value::Null),
        ("/defaultBranchRef", Value::Null),
        ("/pullRequest/baseRef/target/oid", Value::Null),
        ("/defaultBranchRef/target/oid", Value::Null),
        ("/pullRequest/baseRef/target/oid", json!("c".repeat(40))),
        ("/pullRequest/baseRef/name", json!("release")),
        ("/pullRequest/baseRefName", json!("release")),
        ("/defaultBranchRef/name", json!("release")),
    ] {
        let mut invalid = data.clone();
        *invalid.pointer_mut(path).unwrap() = value;
        assert!(parse(&invalid, repo, Some(1)).is_none(), "{path}");
    }
    data["pullRequest"]["baseRef"]["target"]["oid"] = json!("bad");
    data["defaultBranchRef"]["target"]["oid"] = json!("bad");
    assert!(parse(&data, repo, Some(1)).is_none());
}

#[test]
fn promotion_snapshot_binds_bot_history_to_the_live_backlog_and_unique_closing_issue() {
    let repo = "example/demo";
    let mut data = promotion_data(repo);
    let evidence = parse(&data, repo, Some(1)).unwrap();
    assert_eq!(evidence.backlog_owner.as_deref(), Some("agent-alpha[bot]"));
    assert!(evidence.detail.pr.is_authored_by("agent-alpha[bot]"));
    assert_eq!(evidence.history[0].actor, "agent-alpha[bot]");
    assert_eq!(evidence.history[1].actor, "maintainer");
    assert_eq!(evidence.history[1].kind, DraftEventKind::Draft);
    assert!(parse(&data, repo, Some(3)).is_none());
    data["pullRequest"]["timelineItems"]["pageInfo"]["hasNextPage"] = json!(true);
    assert!(parse(&data, repo, Some(1)).is_none());
    data["pullRequest"]["timelineItems"]["pageInfo"]["hasNextPage"] = json!(false);
    data["pullRequest"]["closingIssuesReferences"]["totalCount"] = json!(2);
    assert!(parse(&data, repo, Some(1)).is_none());
}

fn parse(data: &Value, repo: &str, backlog: Option<u64>) -> Option<PromotionSnapshot> {
    let pr = &data["pullRequest"];
    let target = &data["defaultBranchRef"];
    // baseRefOid can predate a clean advance. Fence Ready on the live branch tip.
    let base = &pr["baseRef"];
    let branch = base["name"].as_str()?;
    let tip = base["target"]["oid"].as_str()?;
    if branch.trim().is_empty()
        || branch != pr["baseRefName"].as_str()?
        || branch != target["name"].as_str()?
        || !is_valid_sha40(tip)
        || tip != target["target"]["oid"].as_str()?
    {
        return None;
    }
    let closing = &pr["closingIssuesReferences"];
    let issues = parse_closing_issues(repo, closing).ok()?;
    if issues.len() != 1 || closing["totalCount"] != 1 {
        return None;
    }
    let issue = &closing["nodes"][0];
    let backlog_owner = if let Some(number) = backlog {
        if data["backlog"]["number"] != number {
            return None;
        }
        let doc = parse_backlog_document(data["backlog"]["body"].as_str()?, Some(repo)).ok()?;
        doc.find_valid_row(issues[0])?.2.owner.clone()
    } else {
        None
    };
    let author: GraphqlActor = serde_json::from_value(pr["author"].clone()).ok()?;
    let head = pr["headRefOid"].as_str()?;
    let mut blocking_review = false;
    for review in nodes(&pr["latestOpinionatedReviews"])? {
        if review["state"].as_str()? == "CHANGES_REQUESTED"
            && review["commit"]["oid"].as_str()? == head
        {
            blocking_review = true;
        }
    }
    Some(PromotionSnapshot {
        detail: AgentPullRequestDetail {
            base_sha: tip.into(),
            pr: AgentPullRequest {
                number: pr["number"].as_u64()?,
                node_id: Some(pr["id"].as_str()?.into()),
                closing_issues: Some(issues),
                is_draft: pr["isDraft"].as_bool()?,
                title: pr["title"].as_str()?.into(),
                body: pr["body"].as_str()?.into(),
                state: pr["state"].as_str()?.into(),
                head_ref: pr["headRefName"].as_str()?.into(),
                head_sha: head.into(),
                base_ref: branch.into(),
                author_user_type: Some(ActorUserType::from_github_str(author.typename.as_deref()?)),
                author: Some(author.into_login()),
                is_fork: !pr["headRepository"]["nameWithOwner"]
                    .as_str()?
                    .eq_ignore_ascii_case(repo),
                labels: names(&pr["labels"], "name")?,
                assignees: Vec::new(),
            },
            mergeable: match pr["mergeable"].as_str()? {
                "MERGEABLE" => Some(true),
                "CONFLICTING" => Some(false),
                _ => None,
            },
            mergeable_state: Some(pr["mergeStateStatus"].as_str()?.into()),
            review_decision: pr.get("reviewDecision")?.as_str().map(str::to_owned),
            head_pusher: None,
            created_at: None,
        },
        default_branch: branch.into(),
        base_sha: tip.into(),
        issue_open: issue["state"] == "OPEN",
        issue_labels: names(&issue["labels"], "name")?,
        assignees: names(&issue["assignees"], "login")?,
        backlog_owner,
        delivery_pending: !pr.get("autoMergeRequest")?.is_null()
            || !pr.get("mergeQueueEntry")?.is_null(),
        blocking_review,
        history: history(&pr["timelineItems"])?,
    })
}
