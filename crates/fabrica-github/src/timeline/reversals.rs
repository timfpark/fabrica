use super::{HttpGitHubTimelineClient, merge_ci::Read, validate_repo_slug};
use chrono::{DateTime, SubsecRound, Utc};
use fabrica_core::attempt::is_valid_sha40;
use fabrica_core::merge_ci::VerifiedMerge;
use fabrica_core::reversal::{
    History, REVERSAL_WINDOW, Reversal, ReversalEvidence, Scan, Unresolved,
};
use fabrica_core::telemetry_api::GitHubTimelineClientError as Error;
use serde::Deserialize;
use serde_json::json;
use std::collections::{BTreeMap, HashMap};

const MAX_CANDIDATES: usize = 4;
const QUERY: &str = r"query Reversals($owner:String!, $name:String!, $sha:GitObjectID!, $cursor:GitObjectID!, $resume:Boolean!) {
  repository(owner:$owner, name:$name) {
    nameWithOwner
    original: object(oid:$sha) { ...Change }
    defaultBranchRef { name target { oid ...Page @skip(if:$resume) } }
    resume: object(oid:$cursor) @include(if:$resume) { ...Page }
  }
}
fragment Page on Commit {
  oid history(first:100) { pageInfo { hasNextPage } nodes { ...Change } }
}
fragment Change on Commit {
  oid tree { oid } parents(first:1) { nodes { oid tree { oid } } }
  additions deletions messageBody
}";

#[derive(Deserialize)]
struct Object {
    oid: String,
}

#[derive(Deserialize)]
struct Parent {
    oid: String,
    tree: Object,
}

#[derive(Deserialize)]
struct Nodes<T> {
    nodes: Vec<T>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Change {
    oid: String,
    tree: Object,
    parents: Nodes<Parent>,
    additions: u64,
    deletions: u64,
    message_body: String,
}

impl Change {
    fn parent(&self) -> Result<&Parent, Error> {
        let [parent] = self.parents.nodes.as_slice() else {
            return Err(incomplete());
        };
        if ![&self.oid, &parent.oid, &self.tree.oid, &parent.tree.oid]
            .into_iter()
            .all(|oid| is_valid_sha40(oid))
            || self.oid == parent.oid
        {
            return Err(incomplete());
        }
        Ok(parent)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PageInfo {
    has_next_page: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Page {
    page_info: PageInfo,
    nodes: Vec<Change>,
}

#[derive(Deserialize)]
struct Target {
    oid: String,
    history: Option<Page>,
}

#[derive(Deserialize)]
struct Branch {
    name: String,
    target: Target,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Repository {
    name_with_owner: String,
    default_branch_ref: Branch,
    original: Change,
    resume: Option<Target>,
}

fn incomplete() -> Error {
    Error::Request("incomplete or inconsistent default-branch history".into())
}

#[derive(Deserialize)]
struct Tree {
    sha: String,
    truncated: bool,
    tree: Vec<Entry>,
}

#[derive(Deserialize)]
struct Entry {
    path: String,
    mode: String,
    sha: String,
    #[serde(rename = "type")]
    kind: String,
}

type FileIdentity = (String, String);
type Files = BTreeMap<String, FileIdentity>;
type Delta = BTreeMap<String, (Option<FileIdentity>, Option<FileIdentity>)>;

async fn files(read: &mut Read<'_>, oid: &str) -> Result<Files, Error> {
    let tree: Tree = read.get(&format!("git/trees/{oid}?recursive=1")).await?;
    if tree.sha != oid || tree.truncated {
        return Err(incomplete());
    }
    let mut files = Files::new();
    for entry in tree.tree {
        if entry.kind == "tree" {
            continue;
        }
        if !matches!(
            (entry.kind.as_str(), entry.mode.as_str()),
            ("blob", "100644" | "100755" | "120000") | ("commit", "160000")
        ) || entry.path.is_empty()
            || !is_valid_sha40(&entry.sha)
            || files.insert(entry.path, (entry.mode, entry.sha)).is_some()
        {
            return Err(incomplete());
        }
    }
    Ok(files)
}

async fn delta(read: &mut Read<'_>, before: &str, after: &str) -> Result<Delta, Error> {
    let old = files(read, before).await?;
    let mut new = files(read, after).await?;
    let mut changes = Delta::new();
    for (path, value) in old {
        let replacement = new.remove(&path);
        if replacement.as_ref() != Some(&value) {
            changes.insert(path, (Some(value), replacement));
        }
    }
    changes.extend(
        new.into_iter()
            .map(|(path, value)| (path, (None, Some(value)))),
    );
    Ok(changes)
}

#[derive(Deserialize)]
struct Pull {
    number: u64,
    state: String,
    merged_at: Option<DateTime<Utc>>,
    merge_commit_sha: Option<String>,
    base: Base,
}

#[derive(Deserialize)]
struct Base {
    #[serde(rename = "ref")]
    branch: String,
    repo: Repo,
}

#[derive(Deserialize)]
struct Repo {
    full_name: String,
}

async fn landing(
    read: &mut Read<'_>,
    merge: &VerifiedMerge,
    change: &Change,
) -> Result<Option<Reversal>, Error> {
    let pulls: Vec<Pull> = read
        .get(&format!("commits/{}/pulls?per_page=100", change.oid))
        .await?;
    let [pr] = pulls.as_slice() else {
        return Ok(None);
    };
    if pr.number == 0
        || pr.number == merge.key.pr_number
        || pr.state != "closed"
        || pr.merge_commit_sha.as_ref() != Some(&change.oid)
        || !pr.base.repo.full_name.eq_ignore_ascii_case(&merge.key.repo)
        || pr.base.branch != merge.default_branch
    {
        return Ok(None);
    }
    let parent = change.parent()?;
    Ok(pr.merged_at.map(|landed_at| Reversal {
        sha: change.oid.clone(),
        first_parent: parent.oid.clone(),
        pr_number: pr.number,
        landed_at,
    }))
}

async fn check_candidate(
    read: &mut Read<'_>,
    original: &Change,
    change: &Change,
    has_revert_hint: bool,
    expected: &mut Option<Delta>,
    merge: &VerifiedMerge,
    history: &mut History,
) -> Result<(), Error> {
    let before = &original.parent()?.tree.oid;
    let parent = &change.parent()?.tree.oid;
    if &change.tree.oid != before || parent != &original.tree.oid {
        // Unrelated intervening changes are fine, but the entire path/mode/object
        // delta of this commit must be exactly the original delta in reverse.
        let inverse = match expected {
            Some(inverse) => inverse,
            None => expected.insert(delta(read, &original.tree.oid, before).await?),
        };
        if inverse.is_empty() {
            return Err(incomplete());
        }
        let changes = delta(read, parent, &change.tree.oid).await?;
        if changes != *inverse {
            let partial = changes.iter().any(|(path, pair)| {
                inverse
                    .get(path)
                    .is_some_and(|expected| has_revert_hint || expected == pair)
            });
            if partial
                && landing(read, merge, change)
                    .await?
                    .is_none_or(|pr| pr.landed_at < merge.merged_at + REVERSAL_WINDOW)
            {
                history.unresolved = Some(Unresolved::Partial(change.oid.clone()));
            }
            return Ok(());
        }
    }
    match landing(read, merge, change).await? {
        Some(reversal) => history.observe(merge, reversal),
        None => history.unresolved = Some(Unresolved::AmbiguousLanding(change.oid.clone())),
    }
    Ok(())
}

impl HttpGitHubTimelineClient {
    pub(super) async fn read_reversals(
        &self,
        prior: &ReversalEvidence,
    ) -> Result<ReversalEvidence, Error> {
        let merge = &prior.delivery;
        let repo = &merge.key.repo;
        let (owner, name) = validate_repo_slug(repo)?;
        let cursor = prior.pending.as_ref().map(|scan| &scan.cursor);
        let payload = json!({"query":QUERY,"variables":{
            "owner":owner,"name":name,"sha":merge.sha,"cursor":cursor.unwrap_or(&merge.sha),"resume":cursor.is_some()
        }});
        let started = Utc::now().trunc_subsecs(0);
        let response = self.graphql_page(repo, &payload).await?;
        let mut body: serde_json::Value =
            serde_json::from_str(&response.body).map_err(|_| incomplete())?;
        if let Some(errors) = body.get("errors") {
            if errors
                .as_array()
                .is_some_and(|items| items.iter().any(|e| e["type"] == "RATE_LIMITED"))
            {
                return Err(Error::RateLimited("reversal history rate limited".into()));
            }
            return Err(incomplete());
        }
        let repository: Repository = serde_json::from_value(
            body.pointer_mut("/data/repository")
                .ok_or_else(incomplete)?
                .take(),
        )
        .map_err(|_| incomplete())?;
        let branch = repository.default_branch_ref;
        let original = repository.original;
        let before = original.parent()?;
        if !repository.name_with_owner.eq_ignore_ascii_case(repo)
            || branch.name != merge.default_branch
            || original.oid != merge.sha
            || before.oid != merge.first_parent
            || !is_valid_sha40(&branch.target.oid)
            || before.tree.oid == original.tree.oid
        {
            return Err(incomplete());
        }
        let mut scan = prior.pending.clone().unwrap_or_else(|| Scan {
            cursor: branch.target.oid.clone(),
            history: History {
                head: branch.target.oid.clone(),
                source_through: response.server_date.map(|date| date.min(started)),
                ..History::default()
            },
        });
        let target = if cursor.is_some() {
            repository.resume.ok_or_else(incomplete)?
        } else {
            branch.target
        };
        let page = target.history.ok_or_else(incomplete)?;
        if target.oid != scan.cursor
            || page.nodes.len() > 100
            || page.nodes.first().is_none_or(|node| node.oid != target.oid)
        {
            return Err(incomplete());
        }
        // GitHub's history includes side branches. Follow only the pinned first-parent links.
        let mut nodes = HashMap::new();
        for change in page.nodes {
            if nodes.insert(change.oid.clone(), change).is_some() {
                return Err(incomplete());
            }
        }
        let mut read = Read::new(self, &merge.key)?;
        let mut expected = None;
        let mut candidates = 0;
        let hint = format!("This reverts commit {}", merge.sha);
        while scan.cursor != merge.sha {
            let Some(change) = nodes.remove(&scan.cursor) else {
                if !page.page_info.has_next_page {
                    return Err(incomplete());
                }
                break;
            };
            let parent = change.parent()?;
            let swapped =
                change.tree.oid == before.tree.oid && parent.tree.oid == original.tree.oid;
            let has_revert_hint = change.message_body.contains(&hint);
            // Counts and the conventional revert trailer only select candidates, never prove them.
            if swapped
                || (change.additions == original.deletions
                    && change.deletions == original.additions)
                || has_revert_hint
            {
                if candidates == MAX_CANDIDATES {
                    break;
                }
                candidates += 1;
                check_candidate(
                    &mut read,
                    &original,
                    &change,
                    has_revert_hint,
                    &mut expected,
                    merge,
                    &mut scan.history,
                )
                .await?;
            }
            scan.cursor.clone_from(&parent.oid);
        }
        let mut evidence = prior.clone();
        evidence.read_failed = false;
        if scan.cursor == merge.sha {
            evidence.history = scan.history;
            evidence.pending = None;
        } else {
            evidence.pending = Some(scan);
        }
        Ok(evidence)
    }
}
