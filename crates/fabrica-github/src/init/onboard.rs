//! Reviewable setup via the Git database. Never check out a branch or read the operator's index.

use super::{OnboardingTarget, onboarding_target, preview_setup, provision_setup};
use crate::gh::{
    CreateGitRefResult, GhClient, GhError, GhExecutor, GhPullRequest, RulesetForbidden,
    url_encode_query_component,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use fabrica_core::attempt::is_valid_sha40;
use fabrica_core::config::BacklogConfig;
use fabrica_core::governance::{
    CODEOWNERS_CANONICAL_PATH, CODEOWNERS_SHADOWED_PATHS, DEFAULT_BRANCH_RULESET_NAME,
    RepositoryRule, RulesetAudit, RulesetPayload,
};
use fabrica_core::init::onboard::{
    CONFIG, SetupFiles, audit_onboarding_rules, merged_policy, setup_paths,
};
use fabrica_core::init::{InitActionStatus, InitItemReport};
use serde::Deserialize;
use serde_json::json;
use std::collections::BTreeMap;

pub const BRANCH: &str = "fabrica/onboard";
pub const TITLE: &str = "chore: set up Fabrica";
pub const BODY: &str = "Review the repository setup, local check, required CI contexts and human ownership. After merge, rerun `fabrica onboard`.";
const READ: &str =
    "cannot inspect repository setup; check contents and pull requests read permissions";
const CONFLICT: &str = "inspect conflicting work on fabrica/onboard; no branch will be overwritten";
const CHANGED: &str = "operator, target or setup changed since preview; review again";

#[derive(Deserialize)]
struct Object {
    sha: String,
}

#[derive(Deserialize)]
struct Commit {
    tree: Object,
    #[serde(default)]
    parents: Vec<Object>,
    #[serde(default)]
    message: String,
}

#[derive(Deserialize, PartialEq, Eq)]
struct Entry {
    path: String,
    mode: String,
    sha: String,
}

#[derive(Deserialize)]
struct Tree {
    truncated: bool,
    tree: Vec<Entry>,
}

#[derive(Deserialize)]
struct Blob {
    encoding: String,
    content: String,
}

#[derive(Deserialize)]
struct OwnerErrors {
    errors: Vec<serde::de::IgnoredAny>,
}

type Entries = BTreeMap<String, Entry>;

async fn read<T: serde::de::DeserializeOwned>(
    gh: &GhClient<impl GhExecutor>,
    repo: &str,
    path: &str,
) -> Result<T, &'static str> {
    let response = gh
        .api_request("GET", &format!("/repos/{repo}/{path}"), None, false)
        .await
        .map_err(|_| READ)?;
    if response.link.is_some() {
        return Err("ambiguous paginated setup response; inspect fabrica/onboard manually");
    }
    serde_json::from_str(&response.body).map_err(|_| READ)
}

async fn head(
    gh: &GhClient<impl GhExecutor>,
    repo: &str,
    branch: &str,
) -> Result<Option<String>, &'static str> {
    let path = branch
        .split('/')
        .map(url_encode_query_component)
        .collect::<Vec<_>>()
        .join("/");
    let sha = gh
        .get_git_ref(repo, &format!("heads/{path}"))
        .await
        .map_err(|_| READ)?
        .sha;
    if sha.as_deref().is_some_and(|s| !is_valid_sha40(s)) {
        return Err(READ);
    }
    Ok(sha)
}

async fn snapshot(
    gh: &GhClient<impl GhExecutor>,
    repo: &str,
    sha: &str,
) -> Result<(Commit, Entries), &'static str> {
    let commit: Commit = read(gh, repo, &format!("git/commits/{sha}")).await?;
    if !is_valid_sha40(&commit.tree.sha) {
        return Err(READ);
    }
    let tree: Tree = read(
        gh,
        repo,
        &format!("git/trees/{}?recursive=1", commit.tree.sha),
    )
    .await?;
    if tree.truncated {
        return Err("GitHub truncated the repository tree; review setup manually");
    }
    let paths = setup_paths();
    let mut entries = Entries::new();
    for entry in tree.tree {
        let path = entry.path.as_str();
        if CODEOWNERS_SHADOWED_PATHS.contains(&path) {
            return Err("consolidate CODEOWNERS into .github/CODEOWNERS first");
        }
        if paths.contains(&path) && entry.mode != "100644"
            || entry.mode != "040000"
                && paths.iter().any(|p| {
                    p.strip_prefix(path)
                        .is_some_and(|tail| tail.starts_with('/'))
                })
        {
            return Err("setup path is not a regular file or has an unsafe parent");
        }
        if entry.mode != "040000" {
            entries.insert(entry.path.clone(), entry);
        }
    }
    Ok((commit, entries))
}

async fn files(
    gh: &GhClient<impl GhExecutor>,
    repo: &str,
    entries: &Entries,
    paths: impl IntoIterator<Item = &'static str>,
) -> Result<SetupFiles, &'static str> {
    let mut files = SetupFiles::new();
    for path in paths {
        if let Some(entry) = entries.get(path) {
            if !is_valid_sha40(&entry.sha) {
                return Err(READ);
            }
            let blob: Blob = read(gh, repo, &format!("git/blobs/{}", entry.sha)).await?;
            if blob.encoding != "base64" {
                return Err(READ);
            }
            let bytes = STANDARD
                .decode(blob.content.replace(['\r', '\n'], ""))
                .map_err(|_| READ)?;
            files.insert(
                path.into(),
                String::from_utf8(bytes).map_err(|_| "setup files must be UTF-8")?,
            );
        }
    }
    Ok(files)
}

#[derive(PartialEq, Eq)]
pub struct RepositorySetup {
    pub base: String,
    tree: String,
    pub existing: SetupFiles,
    pub pending: Option<SetupFiles>,
    branch_head: Option<String>,
    pub pull: Option<u64>,
    pub rules: Result<Vec<RepositoryRule>, &'static str>,
}

impl RepositorySetup {
    pub async fn inspect(
        gh: &GhClient<impl GhExecutor>,
        repo: &str,
        branch: &str,
    ) -> Result<Self, &'static str> {
        if branch == BRANCH {
            return Err("fabrica/onboard cannot be the default branch");
        }
        let base = head(gh, repo, branch)
            .await?
            .ok_or("cannot resolve the default branch commit")?;
        let (commit, entries) = snapshot(gh, repo, &base).await?;
        let existing = files(gh, repo, &entries, setup_paths()).await?;
        let branch_head = head(gh, repo, BRANCH).await?;
        let mut setup = Self {
            base,
            tree: commit.tree.sha,
            existing,
            pending: None,
            branch_head,
            pull: None,
            rules: gh
                .get_branch_rules(repo, branch)
                .await
                .map_err(|err| rules_read_error(&err)),
        };
        let Some(sha) = &setup.branch_head else {
            return Ok(setup);
        };
        let owner = repo.split_once('/').ok_or(READ)?.0;
        let pulls: Vec<GhPullRequest> = read(
            gh,
            repo,
            &format!(
                "pulls?state=open&head={owner}%3A{}",
                url_encode_query_component(BRANCH)
            ),
        )
        .await?;
        match pulls.as_slice() {
            [pr] if pr
                .head
                .repo
                .as_ref()
                .is_some_and(|r| r.full_name.eq_ignore_ascii_case(repo))
                && pr.head.ref_name == BRANCH
                && pr.head.sha == *sha
                && pr.base.ref_name == branch
                && pr.state == "open"
                && pr.title == TITLE =>
            {
                setup.pull = Some(pr.number);
                return Ok(setup);
            }
            [] => {}
            _ => return Err(CONFLICT),
        }
        let (candidate, pending) = snapshot(gh, repo, sha).await?;
        let paths = setup_paths();
        if pending
            .iter()
            .any(|(p, item)| !paths.contains(&p.as_str()) && entries.get(p) != Some(item))
            || entries.keys().any(|p| !pending.contains_key(p))
            || candidate.message != TITLE
            || !matches!(candidate.parents.as_slice(), [parent] if parent.sha == setup.base)
        {
            // A merged PR can leave its branch behind. It never authorizes another write.
            return Ok(setup);
        }
        setup.pending = Some(files(gh, repo, &pending, paths).await?);
        Ok(setup)
    }

    pub fn validate(&self, proposed: &SetupFiles) -> Result<(), &'static str> {
        let paths = setup_paths();
        if proposed.len() != paths.len()
            || paths.iter().any(|p| !proposed.contains_key(*p))
            || self.pull.is_some()
            || (proposed != &self.existing
                && self.branch_head.is_some()
                && self.pending.as_ref() != Some(proposed))
        {
            return Err(CONFLICT);
        }
        Ok(())
    }

    async fn publish(
        &self,
        gh: &GhClient<impl GhExecutor>,
        repo: &str,
        proposed: &SetupFiles,
    ) -> Result<String, &'static str> {
        if let Some(sha) = &self.branch_head {
            return Ok(sha.clone());
        }
        let tree: Vec<_> = proposed
            .iter()
            .filter(|(path, text)| self.existing.get(*path) != Some(*text))
            .map(|(path, text)| json!({"path":path,"mode":"100644","type":"blob","content":text}))
            .collect();
        let post = async |kind: &str, payload: serde_json::Value| {
            let response = gh
                .api_request(
                    "POST",
                    &format!("/repos/{repo}/git/{kind}"),
                    Some(&payload),
                    false,
                )
                .await
                .map_err(|_| "cannot prepare setup commit; check contents write access")?;
            let object: Object = serde_json::from_str(&response.body).map_err(|_| READ)?;
            if !is_valid_sha40(&object.sha) {
                return Err(READ);
            }
            Ok(object.sha)
        };
        let tree = post("trees", json!({"base_tree":self.tree,"tree":tree})).await?;
        let sha = post(
            "commits",
            json!({"tree":tree,"parents":[self.base],"message":TITLE}),
        )
        .await?;
        match gh
            .create_git_ref(repo, &format!("refs/heads/{BRANCH}"), &sha)
            .await
        {
            Ok(CreateGitRefResult::Created { .. }) => Ok(sha),
            _ => Err(
                "cannot create fabrica/onboard; check contents write access and existing branches",
            ),
        }
    }

    pub async fn apply(
        &self,
        gh: &GhClient<impl GhExecutor>,
        repo: &str,
        target: &OnboardingTarget,
        proposed: &SetupFiles,
        backlog: &BacklogConfig,
        approved: &[InitItemReport],
    ) -> Result<Option<u64>, &'static str> {
        self.validate(proposed)?;
        let branch = &target.default_branch;
        if onboarding_target(gh, repo).await? != *target
            || Self::inspect(gh, repo, branch).await? != *self
            || preview_setup(gh, repo, backlog).await? != approved
        {
            return Err(CHANGED);
        }
        let (ok, items) = provision_setup(gh, repo, false, backlog, Some(approved)).await;
        if !ok {
            return Err(
                match items
                    .iter()
                    .find(|item| item.status == InitActionStatus::Failed)
                    .map(|item| item.category.as_str())
                {
                    None => CHANGED,
                    Some("label") => "check label creation permissions",
                    Some("backlog_pin") => {
                        "pin the existing Backlog Issue or obtain permission to pin it"
                    }
                    _ => "check Issues write access and the configured Backlog Issue",
                },
            );
        }
        if proposed == &self.existing {
            return Ok(None);
        }
        let sha = self.publish(gh, repo, proposed).await?;
        if head(gh, repo, BRANCH).await?.as_ref() != Some(&sha)
            || head(gh, repo, branch).await?.as_ref() != Some(&self.base)
        {
            return Err(CHANGED);
        }
        let pr = gh
            .create_pull_request(repo, TITLE, BODY, BRANCH, branch, false)
            .await
            .map_err(
                |_| "check pull request write access and the pending fabrica/onboard branch",
            )?;
        if pr.head.sha != sha || pr.head.ref_name != BRANCH {
            return Err("inspect the new PR: fabrica/onboard changed during creation");
        }
        Ok(Some(pr.number))
    }

    pub async fn governance(
        &self,
        gh: &GhClient<impl GhExecutor>,
        repo: &str,
        target: &OnboardingTarget,
    ) -> Result<Governance, &'static str> {
        if self.pull.is_some() {
            return Err("review and merge the setup PR before verifying policy");
        }
        let branch = &target.default_branch;
        let (_, entries) = snapshot(gh, repo, &self.base).await?;
        let merged = files(gh, repo, &entries, [CONFIG, CODEOWNERS_CANONICAL_PATH]).await?;
        let tracked = entries.into_keys().collect::<Vec<_>>();
        let policy = merged_policy(repo, &merged, &tracked)?;
        let owners: OwnerErrors = read(gh, repo, &format!("codeowners/errors?ref={}", self.base))
            .await
            .map_err(
                |_| "cannot validate merged CODEOWNERS on GitHub; check contents: read access",
            )?;
        if !owners.errors.is_empty() {
            return Err(
                "fix GitHub CODEOWNERS errors and verify human owner write access on the default branch",
            );
        }
        let rules = gh
            .get_branch_rules(repo, branch)
            .await
            .map_err(|err| rules_read_error(&err))?;
        let (mut audit, plan) = audit_onboarding_rules(&policy, &rules)?;
        target.audit_merge_method(policy.config.merge.strategy, &mut audit);
        if plan.is_some() {
            for summary in gh
                .list_repo_rulesets(repo, true)
                .await
                .map_err(|err| rules_read_error(&err))?
            {
                if summary.name != DEFAULT_BRANCH_RULESET_NAME {
                    if summary.target != "branch" {
                        continue;
                    }
                    let detail = gh
                        .get_repo_ruleset(repo, summary.id)
                        .await
                        .map_err(|err| rules_read_error(&err))?;
                    if detail
                        .conditions
                        .and_then(|c| c.ref_name)
                        .is_some_and(|refs| !refs.covers_default_branch(branch))
                    {
                        continue;
                    }
                }
                audit.errors.push(format!(
                    "{} Ruleset {:?} ({}): enforcement={}, no active default-branch protection; review its scope and activate compatible rules manually",
                    summary.source_type, summary.name, summary.id, summary.enforcement
                ));
            }
            if target.permissions.as_ref().and_then(|p| p.admin) == Some(false) {
                audit.errors.push(ADMIN.into());
            }
        }
        self.check_target(gh, repo, target).await?;
        Ok(Governance { audit, plan })
    }

    pub async fn check_target(
        &self,
        gh: &GhClient<impl GhExecutor>,
        repo: &str,
        target: &OnboardingTarget,
    ) -> Result<(), &'static str> {
        if onboarding_target(gh, repo).await? != *target
            || head(gh, repo, &target.default_branch).await?.as_ref() != Some(&self.base)
            || head(gh, repo, BRANCH).await? != self.branch_head
        {
            return Err(CHANGED);
        }
        Ok(())
    }

    pub async fn activate(
        &self,
        gh: &GhClient<impl GhExecutor>,
        repo: &str,
        target: &OnboardingTarget,
        approved: &RulesetPayload,
    ) -> Result<Governance, &'static str> {
        let current = self.governance(gh, repo, target).await?;
        if !current.audit.errors.is_empty()
            || current.plan.as_ref().map(RulesetPayload::as_json) != Some(approved.as_json())
        {
            return Err(CHANGED);
        }
        gh.create_repo_ruleset(repo, approved).await.map_err(|err| {
            match err.ruleset_forbidden() {
                Some(RulesetForbidden::PlanRestriction) => PLAN,
                Some(RulesetForbidden::Permission) => ADMIN,
                None => "cannot confirm Ruleset creation; inspect repository rules and plan support before retrying",
            }
        })?;
        self.governance(gh, repo, target).await
    }
}

impl OnboardingTarget {
    pub fn audit_merge_method(
        &self,
        strategy: fabrica_core::config::MergeStrategy,
        audit: &mut RulesetAudit,
    ) {
        if !self.allows(strategy) {
            audit.errors.push(format!(
                "Repository settings disallow merge.strategy: {}",
                json!(strategy)
            ));
        }
    }
}

const ADMIN: &str =
    "use a human repository administrator with administration: write to activate the Ruleset";
const PLAN: &str = "Rulesets: unavailable - upgrade to GitHub Pro, Team or Enterprise for private repository Rulesets";

pub fn rules_read_error(err: &GhError) -> &'static str {
    match err.ruleset_forbidden() {
        Some(RulesetForbidden::PlanRestriction) => PLAN,
        _ => {
            "Rulesets: pending - access unknown; check plan support and contents: read access for repository and inherited Rulesets"
        }
    }
}

pub struct Governance {
    pub audit: RulesetAudit,
    pub plan: Option<RulesetPayload>,
}
