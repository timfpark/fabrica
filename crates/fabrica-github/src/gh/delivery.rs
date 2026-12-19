use super::{CheckRunsEnvelope, GhAuth, GhClient, GhError, GhExecutor, GraphqlResponse};
use fabrica_core::attempt::is_valid_sha40;
use fabrica_core::config::{BranchUpdatePolicy, MergeConfig, MergeMode, MergeStrategy};
use fabrica_core::delivery::{DeliveryEvidence, DeliveryOperation};
use fabrica_core::governance::{QueueParameters, RepositoryRule, RequiredStatusCheck};
use serde::Deserialize;
use serde_json::{Value, json};

const TARGET: &str = r"query DeliveryCapabilities($owner: String!, $name: String!, $branch: String!) {
  repository(owner: $owner, name: $name) {
    nameWithOwner viewerPermission isArchived isDisabled
    squashMergeAllowed rebaseMergeAllowed mergeCommitAllowed autoMergeAllowed
    defaultBranchRef {
      name target { oid }
      branchProtectionRule { lockBranch requiresStatusChecks requiredStatusChecks { context app { databaseId } } }
    }
    mergeQueue(branch: $branch) { configuration { mergeMethod mergingStrategy } }
  }
";

const WORKFLOW_TREES: &str = r"query DeliveryWorkflows($owner: String!, $name: String!, $group: String!, $base: String!) {
  repository(owner: $owner, name: $name) {
    group: object(expression: $group) { ... on Tree { oid } }
    base: object(expression: $base) { ... on Tree { oid } }
  }
}";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Target {
    name_with_owner: String,
    viewer_permission: Option<String>,
    is_archived: bool,
    is_disabled: bool,
    squash_merge_allowed: bool,
    rebase_merge_allowed: bool,
    merge_commit_allowed: bool,
    auto_merge_allowed: bool,
    default_branch_ref: Branch,
    // Explicit null means absent. A missing selection must not authorize a direct merge.
    #[serde(deserialize_with = "Deserialize::deserialize")]
    merge_queue: Option<Queue>,
}

#[derive(Deserialize)]
struct Queue {
    configuration: QueueParameters,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Branch {
    name: String,
    target: Option<Commit>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    branch_protection_rule: Option<Protection>,
}

#[derive(Deserialize)]
struct Commit {
    oid: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Protection {
    lock_branch: bool,
    requires_status_checks: bool,
    required_status_checks: Option<Vec<ClassicCheck>>,
}

#[derive(Deserialize)]
struct ClassicCheck {
    context: String,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    app: Option<App>,
}

#[derive(Deserialize)]
struct App {
    #[serde(rename = "databaseId")]
    id: i64,
}

fn delivery_query(merge: &MergeConfig) -> String {
    let mut query = TARGET.to_owned();
    let input = match merge.mode {
        MergeMode::AutoMerge => Some("EnablePullRequestAutoMergeInput"),
        MergeMode::MergeQueue => Some("EnqueuePullRequestInput"),
        MergeMode::Direct => None,
    };
    if let Some(input) = input {
        query.push_str(r#"operations: __type(name: "Mutation") { fields { name } }"#);
        query.push_str("input: __type(name: \"");
        query.push_str(input);
        query.push_str("\") { inputFields { name } }");
    }
    if merge.update_branch == BranchUpdatePolicy::ServerFirst {
        query.push_str(r#"pr: __type(name: "PullRequest") { fields { name } }"#);
    }
    query.push('}');
    query
}

impl<E: GhExecutor> GhClient<E> {
    /// Combine the same uncached effective rules used by doctor with live repository and actor facts.
    pub async fn delivery_evidence(
        &self,
        repo: &str,
        branch: &str,
        merge: &MergeConfig,
        rules: Vec<RepositoryRule>,
    ) -> Result<DeliveryEvidence, GhError> {
        let (owner, name) = repo
            .split_once('/')
            .ok_or_else(|| GhError::Json("expected owner/name".into()))?;
        let result: GraphqlResponse = self
            .query_graphql(&json!({
                "query": delivery_query(merge), "variables": {"owner":owner, "name":name, "branch":branch}
            }))
            .await?;
        if !result.errors.is_empty() {
            return Err(self.graphql_error(&result.errors, "delivery capabilities"));
        }
        let target: Target = serde_json::from_value(result.data["repository"].clone())
            .map_err(|e| GhError::Json(self.redact(&format!("delivery target: {e}"))))?;
        if !target.name_with_owner.eq_ignore_ascii_case(repo)
            || target.default_branch_ref.name != branch
        {
            return Err(GhError::Json(
                "repository or default branch changed; re-run doctor".into(),
            ));
        }
        let protection = target.default_branch_ref.branch_protection_rule;
        if target.is_archived
            || target.is_disabled
            || protection.as_ref().is_some_and(|p| p.lock_branch)
        {
            return Err(GhError::Json(
                "delivery target is archived, disabled or locked".into(),
            ));
        }
        let mut classic_checks = Vec::new();
        if let Some(policy) = protection.filter(|p| p.requires_status_checks) {
            let checks = policy
                .required_status_checks
                .filter(|c| !c.is_empty())
                .ok_or_else(|| GhError::Json("cannot verify classic required checks".into()))?;
            classic_checks.extend(checks.into_iter().map(|c| RequiredStatusCheck {
                context: c.context,
                integration_id: c.app.map(|app| app.id),
            }));
        }
        let allowed_methods = [
            (MergeStrategy::Squash, target.squash_merge_allowed),
            (MergeStrategy::Merge, target.merge_commit_allowed),
            (MergeStrategy::Rebase, target.rebase_merge_allowed),
        ]
        .into_iter()
        .filter_map(|(method, allowed)| allowed.then_some(method))
        .collect();
        let queue = target.merge_queue.map(|q| q.configuration);
        let group_checks = if merge.mode == MergeMode::MergeQueue && queue.is_some() {
            let base = target
                .default_branch_ref
                .target
                .ok_or_else(|| GhError::Json("missing queue base commit".into()))?;
            self.merge_group_checks(repo, branch, &base.oid).await?
        } else {
            Vec::new()
        };
        let supported = self.delivery_operations(&result.data).await?;
        let permitted = match &self.auth {
            GhAuth::AgentApp(provider) => {
                provider
                    .verify_delivery_grants(repo)
                    .await
                    .map_err(|e| GhError::Json(self.redact(&e.to_string())))?;
                true
            }
            GhAuth::StaticToken(_) => matches!(
                target.viewer_permission.as_deref(),
                Some("WRITE" | "MAINTAIN" | "ADMIN")
            ),
        };
        let mut granted = Vec::new();
        if permitted {
            granted.extend(
                [
                    MergeMode::Direct,
                    MergeMode::AutoMerge,
                    MergeMode::MergeQueue,
                ]
                .map(DeliveryOperation::Merge),
            );
            granted.push(DeliveryOperation::UpdateBranch);
        }
        Ok(DeliveryEvidence {
            default_branch: target.default_branch_ref.name,
            rules,
            allowed_methods,
            auto_merge_enabled: target.auto_merge_allowed,
            queue,
            classic_checks,
            group_checks,
            supported,
            granted,
        })
    }

    async fn delivery_operations(&self, data: &Value) -> Result<Vec<DeliveryOperation>, GhError> {
        let has = |fields: &Value, name: &str| {
            fields
                .as_array()
                .is_some_and(|fields| fields.iter().any(|field| field["name"] == name))
        };
        // Both SHA-pinned REST endpoints are part of these published GitHub API contracts.
        let versions: Vec<String> = self.delivery_get("/versions").await?;
        let mut operations = Vec::new();
        if versions
            .iter()
            .any(|v| matches!(v.as_str(), "2022-11-28" | "2026-03-10"))
        {
            operations.push(DeliveryOperation::Merge(MergeMode::Direct));
            if has(&data["pr"]["fields"], "viewerCanUpdateBranch") {
                operations.push(DeliveryOperation::UpdateBranch);
            }
        }
        let mutation = |name| has(&data["operations"]["fields"], name);
        let input = |name| has(&data["input"]["inputFields"], name);
        if !input("pullRequestId") || !input("expectedHeadOid") {
            return Ok(operations);
        }
        if mutation("enablePullRequestAutoMerge")
            && mutation("disablePullRequestAutoMerge")
            && input("mergeMethod")
            && operations.contains(&DeliveryOperation::Merge(MergeMode::Direct))
        {
            operations.push(DeliveryOperation::Merge(MergeMode::AutoMerge));
        }
        if mutation("enqueuePullRequest") && mutation("dequeuePullRequest") && input("jump") {
            operations.push(DeliveryOperation::Merge(MergeMode::MergeQueue));
        }
        Ok(operations)
    }

    pub(super) async fn delivery_get<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
    ) -> Result<T, GhError> {
        let response = self.api_request("GET", path, None, false).await?;
        serde_json::from_str(&response.body).map_err(|e| GhError::Json(self.redact(&e.to_string())))
    }

    pub(crate) async fn delivery_is_ancestor(
        &self,
        repo: &str,
        ancestor: &str,
        descendant: &str,
    ) -> Result<bool, GhError> {
        if !is_valid_sha40(ancestor) || !is_valid_sha40(descendant) {
            return Err(GhError::Json("invalid delivery comparison SHA".into()));
        }
        // The comparison metadata covers the whole history, independent of commit list paging.
        let comparison: Value = self
            .delivery_get(&format!(
                "/repos/{repo}/compare/{ancestor}...{descendant}?per_page=1"
            ))
            .await?;
        let common = comparison["merge_base_commit"]["sha"].as_str();
        if comparison["base_commit"]["sha"] == ancestor && common.is_some_and(is_valid_sha40) {
            let includes = common == Some(ancestor);
            match (
                comparison["status"].as_str(),
                includes,
                ancestor == descendant,
            ) {
                (Some("identical"), true, true) | (Some("ahead"), true, false) => return Ok(true),
                (Some("behind" | "diverged"), false, false) => return Ok(false),
                _ => {}
            }
        }
        Err(GhError::Json("inconsistent delivery comparison".into()))
    }

    async fn verify_group_base(&self, repo: &str, sha: &str, base: &str) -> Result<(), GhError> {
        if !is_valid_sha40(sha) || !is_valid_sha40(base) {
            return Err(GhError::Json("invalid merge group or base SHA".into()));
        }
        if sha == base {
            return Ok(());
        }
        // A batch can have another group as its first parent, and squash/rebase can
        // advance the target without landing the synthetic commit itself.
        let comparison: Value = self
            .delivery_get(&format!("/repos/{repo}/compare/{base}...{sha}?per_page=1"))
            .await?;
        if comparison["base_commit"]["sha"] != base
            || !comparison["merge_base_commit"]["sha"]
                .as_str()
                .is_some_and(is_valid_sha40)
        {
            return Err(GhError::Json(
                "cannot verify a common ancestor of the merge group and target".into(),
            ));
        }

        // Compare complete workflow trees, not the compare endpoint's capped file list.
        let (owner, name) = repo
            .split_once('/')
            .ok_or_else(|| GhError::Json("expected owner/name".into()))?;
        let result: GraphqlResponse = self
            .query_graphql(&json!({
                "query": WORKFLOW_TREES,
                "variables": {
                    "owner": owner, "name": name,
                    "group": format!("{sha}:.github/workflows"),
                    "base": format!("{base}:.github/workflows")
                }
            }))
            .await?;
        if !result.errors.is_empty() {
            return Err(self.graphql_error(&result.errors, "merge group workflows"));
        }
        let trees = &result.data["repository"];
        let group = trees["group"]["oid"].as_str();
        if !group.is_some_and(is_valid_sha40) || group != trees["base"]["oid"].as_str() {
            return Err(GhError::Json(
                "cannot verify matching merge group and target workflows; verify group CI on the current workflows".into(),
            ));
        }
        Ok(())
    }

    async fn merge_group_checks(
        &self,
        repo: &str,
        branch: &str,
        base: &str,
    ) -> Result<Vec<RequiredStatusCheck>, GhError> {
        #[derive(Deserialize)]
        struct Runs {
            workflow_runs: Vec<Run>,
        }
        #[derive(Deserialize)]
        struct Run {
            event: String,
            status: String,
            head_branch: String,
            head_sha: String,
        }
        #[derive(Deserialize)]
        struct GroupCheck {
            name: String,
            head_sha: String,
            app: super::GitHubId,
            conclusion: Option<String>,
        }
        #[derive(Deserialize)]
        struct Status {
            context: String,
        }
        #[derive(Deserialize)]
        struct Statuses {
            sha: String,
            total_count: usize,
            statuses: Vec<Status>,
        }
        // Never pool producers across SHAs or search older groups for missing checks.
        let runs: Runs = self
            .delivery_get(&format!(
                "/repos/{repo}/actions/runs?event=merge_group&status=completed&per_page=100"
            ))
            .await?;
        let prefix = format!("gh-readonly-queue/{branch}");
        let run = runs.workflow_runs.into_iter().find(|run| {
            run.event == "merge_group"
                && run.status == "completed"
                && run.head_branch.rsplit_once('/').is_some_and(|(target, _)| target == prefix)
        }).ok_or_else(|| {
            GhError::Json("no target run in the latest 100 completed merge_group Actions runs; verify group CI".into())
        })?;
        let sha = run.head_sha;
        self.verify_group_base(repo, &sha, base).await?;
        let path = format!("/repos/{repo}/commits/{sha}/check-runs?per_page=100");
        let mut total = 0;
        let (runs, _) = self
            .get_paginated::<CheckRunsEnvelope<GroupCheck>, _>(&path, false, |page| {
                total = total.max(page.total_count.unwrap_or_default());
                page.check_runs
            })
            .await?;
        if runs.len() < total || runs.iter().any(|r| r.head_sha != sha) {
            return Err(GhError::Pagination(
                "incomplete or mismatched merge group checks".into(),
            ));
        }
        let mut checks = runs
            .into_iter()
            .filter(|r| {
                matches!(
                    r.conclusion.as_deref(),
                    Some("success" | "failure" | "timed_out")
                )
            })
            .map(|r| RequiredStatusCheck {
                context: r.name,
                integration_id: i64::try_from(r.app.id).ok(),
            })
            .collect::<Vec<_>>();
        let mut expected = 0;
        let mut same_sha = true;
        let (statuses, _) = self
            .get_paginated::<Statuses, _>(
                &format!("/repos/{repo}/commits/{sha}/status?per_page=100"),
                false,
                |page| {
                    same_sha &= page.sha == sha;
                    expected = expected.max(page.total_count);
                    page.statuses
                },
            )
            .await?;
        if !same_sha || statuses.len() < expected {
            return Err(GhError::Pagination(
                "incomplete or mismatched merge group statuses".into(),
            ));
        }
        checks.extend(statuses.into_iter().map(|status| RequiredStatusCheck {
            context: status.context,
            integration_id: None,
        }));
        Ok(checks)
    }
}
