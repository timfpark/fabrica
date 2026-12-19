use fabrica_core::config::FabricaConfig;
use fabrica_core::governance::{RulesetOptions, build_default_branch_ruleset};
use serde_json::{Value, json};

pub fn rules() -> Value {
    build_default_branch_ruleset(&FabricaConfig::default(), &RulesetOptions::default())
        .unwrap()
        .as_json()["rules"]
        .clone()
}

pub fn target(branch: &str) -> Value {
    json!({"data":{"repository":{
        "nameWithOwner":"example-org/example-repo",
        "defaultBranchRef":{"name":branch,"branchProtectionRule":null},
        "isArchived":false, "isDisabled":false, "viewerPermission":"WRITE",
        "squashMergeAllowed":true, "mergeCommitAllowed":false, "rebaseMergeAllowed":false,
        "autoMergeAllowed":false, "mergeQueue":null
    }}})
}

pub fn empty_pending() -> Value {
    json!({"data":{"repository":{
        "nameWithOwner":"example-org/example-repo",
        "pullRequests":{"nodes":[],"totalCount":0,"pageInfo":{"hasNextPage":false,"endCursor":null}}
    }}})
}
