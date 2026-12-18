use super::*;
use crate::agent_adapter::{GitHubAgentAdapter, map_pr};
use fabrica_core::agent::{AgentPullRequest, GitHubAgentPort};
use fabrica_core::config::{BranchUpdatePolicy, FabricaConfig, MergeMode};
use fabrica_core::delivery::{DeliveryEvidence, DeliveryOperation};
use fabrica_core::governance::{RequiredStatusCheck, RulesetOptions, build_default_branch_ruleset};
use serde_json::{Value, json};

const REPO: &str = "example/demo";
const BRANCH: &str = "release/stable";

fn response(value: &Value) -> GhCommandOutput {
    http_200_with_headers("ETag: \"snapshot\"\r\n", &value.to_string())
}

fn target() -> Value {
    json!({"data":{"repository":{
        "nameWithOwner":REPO,"defaultBranchRef":{"name":BRANCH,"branchProtectionRule":null,"target":{"oid":"b".repeat(40)}},
        "isArchived":false,"isDisabled":false,"viewerPermission":"WRITE",
        "squashMergeAllowed":true,"mergeCommitAllowed":false,"rebaseMergeAllowed":false,
        "autoMergeAllowed":true,"mergeQueue":null
    }, "input":{"inputFields":[{"name":"expectedHeadOid"},{"name":"pullRequestId"},{"name":"mergeMethod"},{"name":"jump"}]},
    "pr":{"fields":[{"name":"viewerCanUpdateBranch"}]},
    "operations":{"fields":[{"name":"enablePullRequestAutoMerge"},{"name":"disablePullRequestAutoMerge"},
        {"name":"enqueuePullRequest"},{"name":"dequeuePullRequest"}]}}})
}

fn rules(config: &FabricaConfig) -> Value {
    build_default_branch_ruleset(config, &RulesetOptions::default())
        .unwrap()
        .as_json()["rules"]
        .clone()
}

fn owned_pr() -> AgentPullRequest {
    map_pr(
        serde_json::from_value(json!({
            "number":2,"title":"feat","user":{"login":"agent"},"state":"open",
            "head":{"ref":"feature","sha":"a".repeat(40),"repo":{"full_name":REPO}},
            "base":{"ref":BRANCH,"sha":"b".repeat(40),"repo":{"full_name":REPO}}
        }))
        .unwrap(),
    )
}

fn queue_target() -> Value {
    let mut repo = target();
    repo["data"]["repository"]["mergeQueue"] =
        json!({"configuration":{"mergeMethod":"SQUASH","mergingStrategy":"ALLGREEN"}});
    repo
}

fn group_runs(sha: &str) -> GhCommandOutput {
    response(&json!({"workflow_runs":[
        {"event":"pull_request","status":"completed","head_branch":"gh-readonly-queue/release/stable/pr-4","head_sha":"a".repeat(40)},
        {"event":"merge_group","status":"in_progress","head_branch":"gh-readonly-queue/release/stable/pr-3","head_sha":"d".repeat(40)},
        {"event":"merge_group","status":"completed","head_branch":"gh-readonly-queue/release/stable/other/pr-2","head_sha":"e".repeat(40)},
        {"event":"merge_group","status":"completed","head_branch":"gh-readonly-queue/release/stable/pr-2","head_sha":sha},
        {"event":"merge_group","status":"completed","head_branch":"gh-readonly-queue/release/stable/pr-1","head_sha":"f".repeat(40)}
    ]}))
}

#[tokio::test]
async fn delivery_checks_live_target_and_grants_without_writes_or_polling_cache() {
    let config = FabricaConfig::default();
    let mut denied = target();
    denied["data"]["repository"]["viewerPermission"] = json!("READ");
    let mut partial = target();
    partial["data"]["repository"]
        .as_object_mut()
        .unwrap()
        .remove("mergeQueue");
    let client = Arc::new(check_client(vec![
        response(&rules(&config)),
        response(&target()),
        response(&json!(["2022-11-28"])),
        response(&rules(&config)),
        response(&denied),
        response(&json!(["2022-11-28"])),
        response(&rules(&config)),
        response(&partial),
    ]));
    let adapter = GitHubAgentAdapter::new(client.clone());
    let read = || adapter.delivery_evidence(REPO, BRANCH, &config);
    let before = read().await.unwrap();
    before.check(&config, BRANCH).unwrap();
    assert!(
        read()
            .await
            .unwrap()
            .check(&config, BRANCH)
            .unwrap_err()
            .contains("permission")
    );
    assert!(read().await.is_err());
    for call in client.executor.calls.lock().unwrap().iter() {
        assert!(
            !call
                .args
                .iter()
                .any(|arg| arg.starts_with("If-None-Match:"))
        );
        if call.args[3] == "POST" {
            assert_eq!(call.args[4], "/graphql");
            let body: Value = serde_json::from_str(call.input_body.as_ref().unwrap()).unwrap();
            assert!(body["query"].as_str().unwrap().starts_with("query "));
            assert_eq!(body["variables"]["branch"], BRANCH);
        } else {
            assert_eq!(call.args[3], "GET");
        }
    }
}

async fn completed_group() -> (FabricaConfig, DeliveryEvidence) {
    let mut config = FabricaConfig::default();
    config.merge.mode = MergeMode::MergeQueue;
    let mut policy = rules(&config);
    let active = policy.as_array_mut().unwrap();
    active.push(json!({"type":"merge_queue","parameters":{"merge_method":"SQUASH","grouping_strategy":"ALLGREEN"}}));
    active.push(
        json!({"type":"required_status_checks","parameters":{"required_status_checks":[
            {"context":"build","integration_id":42},{"context":"external"}
        ]}}),
    );
    let sha = "c".repeat(40);
    let base = "b".repeat(40);
    let workflows = "f".repeat(40);
    let client = check_client(vec![
        response(&queue_target()),
        group_runs(&sha),
        // The synthetic group and the new squash commit share the former target tip.
        response(&json!({"base_commit":{"sha":base},"merge_base_commit":{"sha":"a".repeat(40)}})),
        response(
            &json!({"data":{"repository":{"group":{"oid":workflows},"base":{"oid":workflows}}}}),
        ),
        response(&json!({"total_count":2,"check_runs":[
            {"head_sha":sha,"name":"build","app":{"id":42},"conclusion":"success"},
            {"head_sha":sha,"name":"PR only","app":{"id":42},"conclusion":"skipped"}
        ]})),
        response(&json!({"sha":sha,"total_count":1,"statuses":[{"context":"external"}]})),
        response(&json!(["2022-11-28"])),
    ]);
    let evidence = client
        .delivery_evidence(
            REPO,
            BRANCH,
            &config.merge,
            serde_json::from_value(policy).unwrap(),
        )
        .await
        .unwrap();
    let calls = client.executor.calls.lock().unwrap();
    assert!(calls[1].args[4].contains("status=completed"));
    assert!(calls[2].args[4].contains(&format!("/compare/{base}...{sha}")));
    let body: Value = serde_json::from_str(calls[3].input_body.as_ref().unwrap()).unwrap();
    assert_eq!(
        body["variables"]["group"],
        format!("{sha}:.github/workflows")
    );
    assert_eq!(
        body["variables"]["base"],
        format!("{base}:.github/workflows")
    );
    assert!(calls[4].args[4].contains(&format!("/commits/{sha}/check-runs")));
    (config, evidence)
}

#[tokio::test]
async fn delivery_dispatch_rechecks_required_coverage_without_pinning_optional_jobs() {
    let (config, previous) = completed_group().await;
    let pr = owned_pr();
    let mut live = previous.clone();
    live.group_checks.reverse();
    live.group_checks.push(RequiredStatusCheck {
        context: "optional".into(),
        integration_id: None,
    });
    live.check_dispatch(&config, &previous, &pr, "agent")
        .unwrap();

    // Making that optional job mandatory is drift even though coverage still passes.
    live.classic_checks
        .push(live.group_checks.last().unwrap().clone());
    live.check(&config, BRANCH).unwrap();
    assert!(
        live.check_dispatch(&config, &previous, &pr, "agent")
            .is_err()
    );

    let mut missing = previous.clone();
    missing.group_checks[0].integration_id = Some(9);
    assert!(
        missing
            .check_dispatch(&config, &previous, &pr, "agent")
            .is_err()
    );
}

#[tokio::test]
async fn delivery_queue_requires_producers_on_one_actual_group_and_matching_app() {
    let (mut config, mut evidence) = completed_group().await;
    evidence.check(&config, BRANCH).unwrap();
    assert!(config.merge.check_runner_support().is_err());
    for context in ["PR only", "fabrica/local-check"] {
        let mut missing = evidence.clone();
        missing.classic_checks.push(RequiredStatusCheck {
            context: context.into(),
            integration_id: None,
        });
        assert!(missing.check(&config, BRANCH).is_err());
    }
    evidence.group_checks[0].integration_id = Some(9);
    assert!(evidence.check(&config, BRANCH).is_err());
    evidence.group_checks[0].integration_id = Some(42);
    evidence.group_checks.pop();
    assert!(evidence.check(&config, BRANCH).is_err());
    for mode in [MergeMode::Direct, MergeMode::AutoMerge] {
        config.merge.mode = mode;
        assert!(
            evidence
                .check(&config, BRANCH)
                .unwrap_err()
                .contains("merge_queue")
        );
    }
}

#[tokio::test]
async fn delivery_queue_rejects_unverified_history_or_changed_workflows() {
    let mut config = FabricaConfig::default();
    config.merge.mode = MergeMode::MergeQueue;
    for (ancestor, diagnostic) in [(None, "ancestor"), (Some("a".repeat(40)), "workflows")] {
        let client = check_client(vec![
            response(&queue_target()),
            group_runs(&"c".repeat(40)),
            response(
                &json!({"base_commit":{"sha":"b".repeat(40)},"merge_base_commit":{"sha":ancestor}}),
            ),
            response(
                &json!({"data":{"repository":{"group":{"oid":"e".repeat(40)},"base":{"oid":"f".repeat(40)}}}}),
            ),
        ]);
        let error = client
            .delivery_evidence(REPO, BRANCH, &config.merge, vec![])
            .await
            .unwrap_err();
        assert!(error.to_string().contains(diagnostic), "{error}");
    }
}

#[tokio::test]
async fn delivery_rejects_unsupported_operations_and_foreign_heads() {
    let mut config = FabricaConfig::default();
    config.merge.mode = MergeMode::AutoMerge;
    config.merge.update_branch = BranchUpdatePolicy::ServerFirst;
    let client = check_client(vec![response(&target()), response(&json!(["2022-11-28"]))]);
    let mut evidence = client
        .delivery_evidence(
            REPO,
            BRANCH,
            &config.merge,
            serde_json::from_value(rules(&config)).unwrap(),
        )
        .await
        .unwrap();
    let mut pr = owned_pr();
    evidence
        .check_dispatch(&config, &evidence, &pr, "agent")
        .unwrap();
    assert!(
        evidence
            .check_dispatch(&config, &evidence, &pr, "other")
            .is_err()
    );
    pr.is_fork = true;
    assert!(
        evidence
            .check_dispatch(&config, &evidence, &pr, "agent")
            .is_err()
    );
    evidence
        .granted
        .retain(|op| *op != DeliveryOperation::UpdateBranch);
    config.merge.update_branch = BranchUpdatePolicy::Local;
    evidence.check(&config, BRANCH).unwrap();
    config.merge.update_branch = BranchUpdatePolicy::ServerFirst;
    assert!(
        evidence
            .check(&config, BRANCH)
            .unwrap_err()
            .contains("permission")
    );
    evidence
        .supported
        .retain(|op| *op != DeliveryOperation::UpdateBranch);
    assert!(
        evidence
            .check(&config, BRANCH)
            .unwrap_err()
            .contains("support")
    );
}
