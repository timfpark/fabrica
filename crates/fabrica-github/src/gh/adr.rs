use super::{GhClient, GhError, GhExecutor, GraphqlPageInfo, GraphqlResponse};
use fabrica_core::adr::{Allocations, number};
use fabrica_core::attempt::is_valid_sha40;
use serde::Deserialize;
use serde_json::json;
use std::collections::{BTreeMap, HashSet};

const INDEX: &str = r"query AdrIndex($owner: String!, $name: String!, $base: String!, $after: String) {
  repository(owner: $owner, name: $name) {
    nameWithOwner
    defaultBranchRef { name target { oid } }
    pullRequests(first: 25, after: $after, baseRefName: $base, states: [OPEN],
                 orderBy: { field: CREATED_AT, direction: ASC }) {
      totalCount pageInfo { hasNextPage endCursor }
      nodes { number baseRefName headRefOid changedFiles }
    }
  }
}";

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct Pr {
    number: u64,
    base_ref_name: String,
    head_ref_oid: String,
    changed_files: usize,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Page {
    nodes: Vec<Pr>,
    total_count: usize,
    page_info: GraphqlPageInfo,
}

#[derive(Deserialize)]
struct Tree {
    truncated: bool,
    tree: Vec<Entry>,
}

#[derive(Deserialize)]
struct Entry {
    path: String,
    sha: String,
    r#type: String,
}

#[derive(Deserialize)]
struct File {
    filename: String,
    status: String,
}

fn incomplete() -> GhError {
    GhError::Pagination("Incomplete or changing ADR evidence; verify the default branch, Contents and Pull requests read access, then retry.".into())
}

impl<E: GhExecutor> GhClient<E> {
    async fn adr_index(
        &self,
        repo: &str,
        branch: &str,
    ) -> Result<(String, BTreeMap<u64, Pr>), GhError> {
        let (owner, name) =
            fabrica_core::pool::validate_repo_slug(repo).map_err(|_| incomplete())?;
        let mut prs = BTreeMap::new();
        let mut seen = HashSet::new();
        let mut cursor = None;
        let mut snapshot = None;
        loop {
            let response: GraphqlResponse = self
                .query_graphql(&json!({
                    "query": INDEX,
                    "variables":{"owner":owner,"name":name,"base":branch,"after":cursor}
                }))
                .await?;
            if !response.errors.is_empty() {
                return Err(self.graphql_error(&response.errors, "ADR discovery"));
            }
            let data = &response.data["repository"];
            let default = &data["defaultBranchRef"];
            let sha = default["target"]["oid"]
                .as_str()
                .filter(|s| is_valid_sha40(s))
                .ok_or_else(incomplete)?;
            let page: Page =
                serde_json::from_value(data["pullRequests"].clone()).map_err(|_| incomplete())?;
            if !data["nameWithOwner"]
                .as_str()
                .is_some_and(|s| s.eq_ignore_ascii_case(repo))
                || default["name"] != branch
                || page.nodes.len() > 25
                || (page.nodes.is_empty() && page.total_count != 0)
                || snapshot
                    .replace((sha.to_owned(), page.total_count))
                    .is_some_and(|(tip, count)| tip != sha || count != page.total_count)
            {
                return Err(incomplete());
            }
            if page.total_count > 100 {
                return Err(GhError::Pagination("ADR discovery exceeds 100 open PRs targeting the default branch; narrow the queue before retrying.".into()));
            }
            for pr in page.nodes {
                if pr.number == 0
                    || pr.base_ref_name != branch
                    || !is_valid_sha40(&pr.head_ref_oid)
                    || prs.insert(pr.number, pr).is_some()
                {
                    return Err(incomplete());
                }
            }
            if page.page_info.has_next_page != (prs.len() < page.total_count)
                || prs.len() > page.total_count
            {
                return Err(incomplete());
            }
            cursor = page.page_info.next_cursor(
                "ADR proposals",
                &mut seen,
                self.max_pagination_pages,
            )?;
            if cursor.is_none() {
                return Ok((sha.to_owned(), prs));
            }
        }
    }

    async fn merged_adrs(
        &self,
        repo: &str,
        tip: &str,
        live: &mut Allocations,
    ) -> Result<(), GhError> {
        let mut sha = tip.to_owned();
        for directory in [Some("docs"), Some("adrs"), None] {
            let resp = self
                .api_request(
                    "GET",
                    &format!("/repos/{repo}/git/trees/{sha}"),
                    None,
                    false,
                )
                .await?;
            let tree: Tree = serde_json::from_str(&resp.body).map_err(|_| incomplete())?;
            if tree.truncated
                || tree
                    .tree
                    .iter()
                    .any(|e| e.path.is_empty() || !is_valid_sha40(&e.sha))
            {
                return Err(incomplete());
            }
            if let Some(dir) = directory {
                let Some(entry) = tree.tree.into_iter().find(|e| e.path == dir) else {
                    return Ok(());
                };
                if entry.r#type != "tree" {
                    return Err(incomplete());
                }
                sha = entry.sha;
            } else {
                for entry in tree.tree {
                    if let Some(n) = number(&format!("docs/adrs/{}", entry.path))
                        && (entry.r#type != "blob" || !live.merged.insert(n))
                    {
                        return Err(incomplete());
                    }
                }
            }
        }
        Ok(())
    }

    pub async fn adr_allocations(
        &self,
        repo: &str,
        branch: &str,
        current: Option<u64>,
    ) -> Result<Allocations, GhError> {
        let snapshot = self.adr_index(repo, branch).await?;
        if current.is_some_and(|n| !snapshot.1.contains_key(&n)) {
            return Err(GhError::Pagination("Current PR missing from the live default-branch queue. Check its number, state and base.".into()));
        }
        let mut live = Allocations::default();
        self.merged_adrs(repo, &snapshot.0, &mut live).await?;
        let mut remaining = 10_000_usize;
        for (&id, pr) in &snapshot.1 {
            if Some(id) == current {
                continue;
            }
            if pr.changed_files > 3000 || pr.changed_files > remaining {
                return Err(GhError::Pagination(format!(
                    "Cannot verify ADRs at PR #{id}: split large changes (3,000 files per PR, 10,000 total) and retry."
                )));
            }
            remaining -= pr.changed_files;
            let (files, _) = self
                .get_paginated_list::<File>(
                    &format!("/repos/{repo}/pulls/{id}/files?per_page=100"),
                    false,
                )
                .await?;
            let mut paths = HashSet::new();
            if files.len() != pr.changed_files {
                return Err(incomplete());
            }
            for file in &files {
                if file.filename.is_empty() || !paths.insert(&file.filename) {
                    return Err(incomplete());
                }
                match file.status.as_str() {
                    "added" | "copied" | "renamed" => {
                        if let Some(n) = number(&file.filename) {
                            live.open.push((n, id));
                        }
                    }
                    "removed" | "modified" | "changed" | "unchanged" => {}
                    _ => return Err(incomplete()),
                }
            }
        }
        // REST PR file lists aren't head-pinned. Fence them with a second uncached index.
        if self.adr_index(repo, branch).await? != snapshot {
            return Err(incomplete());
        }
        Ok(live)
    }
}
