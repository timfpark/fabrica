use super::*;
use fabrica_core::backlog::DependencySource;
use fabrica_core::config::FabricaConfig;
use serde_json::{Value, json};

const REPO: &str = "example/demo";
const HEADER: &str =
    "| # | Work item | Subsystems | Owner | Outcome | Prerequisite |\n|---|---|---|---|---|---|\n";

fn backlog(rows: &str) -> GhCommandOutput {
    http_200_with_headers(
        "",
        &json!({
            "number":1,"title":"Queue","state":"open","body":format!("{HEADER}{rows}")
        })
        .to_string(),
    )
}

fn repository(fields: Value) -> GhCommandOutput {
    repository_with_errors(fields, &[])
}

fn repository_with_errors(fields: Value, errors: &[Value]) -> GhCommandOutput {
    let mut data = fields;
    data["nameWithOwner"] = json!(REPO);
    http_200_with_headers(
        "",
        &json!({"data":{"repository":data},"errors":errors}).to_string(),
    )
}

fn inventory(prs: &[Value]) -> GhCommandOutput {
    repository(json!({"defaultBranchRef":{"name":"main"},
        "pullRequests":{"nodes":prs,"totalCount":prs.len(),"pageInfo":{"hasNextPage":false}}}))
}

fn issue(n: u64, labels: &[&str]) -> Value {
    let labels: Vec<_> = labels.iter().map(|name| json!({"name":name})).collect();
    json!({"__typename":"Issue","number":n,"state":"OPEN","stateReason":null,
        "labels":{"totalCount":labels.len(),"nodes":labels},
        "assignees":{"totalCount":0,"nodes":[]}})
}

fn table() -> FabricaConfig {
    let mut config = FabricaConfig::default();
    config.backlog.dependency_source = DependencySource::Table;
    config.limits.max_active_backlog_items = 2;
    config
}

async fn report(client: &GhClient<MockGhExecutor>, window: u8) -> Value {
    serde_json::to_value(
        client
            .backlog_capacity(REPO, 1, &table(), window)
            .await
            .unwrap(),
    )
    .unwrap()
}

#[tokio::test]
async fn blocked_first_fifty_are_not_available_slots_and_reads_stop_at_the_window() {
    let mut rows = String::new();
    let mut issues = json!({});
    for n in 2..=61 {
        let dep = if n <= 39 { "#40" } else { "None" };
        writeln!(
            rows,
            "| {n} | #{n} Work | `agent` | | Ready for implementation | {dep} |"
        )
        .unwrap();
        if n <= 51 {
            issues[format!("i{n}")] = issue(n, if n >= 40 { &["needs-human"] } else { &[] });
        }
    }
    let client = check_client(vec![backlog(&rows), inventory(&[]), repository(issues)]);
    let result = report(&client, 50).await;
    assert_eq!(result["eligible_count"], 0);
    assert_eq!(result["first_eligible_rank"], Value::Null);
    assert_eq!(result["available_slots"], 2);
    assert_eq!(result["low_inventory"], true);
    assert_eq!(result["rows"].as_array().unwrap().len(), 50);
    assert_eq!(result["actions"][0]["immediate"], json!([40]));
    assert_eq!(result["actions"][0]["reachable_count"], 38);
    let calls = client.executor.calls.lock().unwrap();
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[0].args[3], "GET");
    for call in &calls[1..] {
        assert_eq!(call.args[4], "/graphql");
        let payload: Value = serde_json::from_str(call.input_body.as_ref().unwrap()).unwrap();
        let query = payload["query"].as_str().unwrap();
        assert!(query.starts_with("query") && !query.contains("mutation"));
        assert!(!query.contains("i52:"));
    }
}

#[tokio::test]
async fn merge_releases_only_direct_otherwise_eligible_rows_in_a_diamond() {
    let rows = "\
| 2 | #2 Work | | | Needs triage | None |
| 22 | #22 Work | | | Ready for human merge: PR #3 | None |
| 4 | #4 Work | | | | #22 |
| 5 | #5 Work | | | | #22 |
| 6 | #6 Work | | | | #4, #5 |
| 7 | #7 Work | | | | #22, #2 |
| 8 | #8 Work | | | | #22 |
| 9 | #9 Work | | | | None |
| 10 | #10 Work | | | Blocked on prerequisites | None |
| 11 | #11 Work | | `@agent` | | None |
";
    let mut issues = json!({"i2":issue(2, &["needs-triage","blocked"]),
        "i22":issue(22, &["needs-human"]), "i8":issue(8, &["needs-clarification"])});
    for n in [4, 5, 6, 7, 9, 10, 11] {
        issues[format!("i{n}")] = issue(n, &[]);
    }
    issues["i9"]["assignees"] = json!({"totalCount":1,"nodes":[{"login":"operator"}]});
    let mut pr = pending::pr();
    pr["labels"]["nodes"][0]["name"] = json!("needs-human");
    for (mergeable, status) in [
        ("MERGEABLE", "CLEAN"),
        ("CONFLICTING", "DIRTY"),
        ("UNKNOWN", "UNKNOWN"),
    ] {
        pr["mergeable"] = json!(mergeable);
        pr["mergeStateStatus"] = json!(status);
        let client = check_client(vec![
            backlog(rows),
            inventory(&[pr.clone()]),
            repository(issues.clone()),
        ]);
        let result = report(&client, 50).await;
        assert_eq!(result["eligible"], json!([10]));
        assert_eq!(result["first_eligible_rank"], 9);
        assert_eq!(result["occupied_slots"], 2);
        assert_eq!(result["available_slots"], 0);
        assert_eq!(result["rows"][5]["open_prerequisites"], json!([2, 22]));
        assert_eq!(result["shared_blockers"]["22"], json!([4, 5, 7, 8]));
        let actions = result["actions"].as_array().unwrap();
        if status == "CLEAN" {
            assert_eq!(actions[0]["immediate"], json!([4, 5]));
            assert_eq!(actions[0]["reachable_count"], 5);
            assert!(actions[1..].iter().all(|a| a["immediate_count"] == 0));
        } else {
            assert!(actions.iter().all(|a| a["issue"] != 22));
            let reason = result["rows"][1].to_string();
            assert!(reason.contains(if status == "DIRTY" {
                "conflict"
            } else {
                "unknown"
            }));
            assert!(reason.contains(&"a".repeat(40)));
        }
    }
}

#[tokio::test]
async fn missing_issues_preserve_live_siblings_and_skip_out_of_range_prerequisites() {
    let rows = "\
| 2 | #2 Work | | | | None |
| 5 | #5 Work | | | | #6, #2147483648 |
| 6 | #6 Work | | | | None |
| 2147483648 | #2147483648 Work | | | | #2, #2147483649 |
";
    let client = check_client(vec![
        backlog(rows),
        inventory(&[]),
        repository_with_errors(
            json!({"i2":issue(2,&[]),"i5":issue(5,&[]),"i6":null}),
            &[json!({"type":"NOT_FOUND","path":["repository","i6"],
                "message":"Could not resolve to an issue or pull request with the number of 6."})],
        ),
    ]);
    let result = report(&client, 4).await;
    assert_eq!(result["eligible"], json!([2]));
    assert_eq!(result["first_eligible_rank"], 1);
    assert!(result["eligible_count"].is_null());
    assert_eq!(
        result["rows"][1]["reasons"],
        json!(["#6: missing_issue", "#2147483648: missing_issue"])
    );
    assert!(result["rows"][2].to_string().contains("missing"));
    assert_eq!(result["rows"][3]["open_prerequisites"], json!([2]));
    let calls = client.executor.calls.lock().unwrap();
    assert_eq!(calls.len(), 3);
    assert!(!calls[2].input_body.as_ref().unwrap().contains("2147483648"));
}

#[tokio::test]
async fn capacity_rejects_errors_outside_missing_batch_items() {
    for error in [
        json!({"type":"NOT_FOUND","path":["repository","i2"]}),
        json!({"type":"NOT_FOUND","path":["repository","i7"]}),
        json!({"type":"NOT_FOUND","path":["repository","i6","labels"]}),
        json!({"type":"FORBIDDEN","path":["repository","i6"]}),
        json!({"type":"RATE_LIMITED","path":["repository","i6"]}),
    ] {
        let client = check_client(vec![
            backlog("| 2 | #2 Work | | | | None |\n| 6 | #6 Work | | | | None |\n"),
            inventory(&[]),
            repository_with_errors(
                json!({"i2":issue(2,&[]),"i6":null,"i7":null}),
                &[
                    json!({"type":"NOT_FOUND","path":["repository","i6"]}),
                    error,
                ],
            ),
        ]);
        let result = report(&client, 2).await;
        assert_eq!(result["eligible"], json!([]));
        assert!(
            result["warnings"][0]
                .as_str()
                .unwrap()
                .contains("evidence incomplete")
        );
    }
}

#[tokio::test]
async fn missing_cyclic_and_partial_evidence_never_yields_confident_zero_or_actions() {
    let rows =
        "| 2 | #2 Work | | | | #4 |\n| 4 | #4 Work | | | | #2 |\n| 5 | #5 Work | | | | #6 |\n";
    let client = check_client(vec![
        backlog(rows),
        inventory(&[]),
        repository(json!({"i2":issue(2,&["needs-human"]),"i4":issue(4,&[]),"i5":issue(5,&[])})),
        repository(json!({"i6":null})),
    ]);
    let result = report(&client, 50).await;
    assert!(result["rows"][0].to_string().contains("cycle"));
    assert!(result["rows"][2].to_string().contains("missing"));
    assert!(result["eligible_count"].is_null());
    assert_eq!(result["actions"], json!([]));

    let client = check_client(vec![
        backlog("| 2 | #2 Work | | | | None |\n"),
        repository(json!({"defaultBranchRef":{"name":"main"},
            "pullRequests":{"nodes":[],"totalCount":101,"pageInfo":{"hasNextPage":true}}})),
        repository(json!({"i2":issue(2,&["needs-human"])})),
    ]);
    let result = report(&client, 1).await;
    assert!(result["available_slots"].is_null() && result["eligible_count"].is_null());
    assert_eq!(result["actions"], json!([]));
    assert!(
        result["warnings"][0]
            .as_str()
            .unwrap()
            .contains("truncated")
    );
}

#[tokio::test]
async fn configured_sources_detect_only_the_combined_cycle_and_reject_incomplete_connections() {
    let rows = "| 2 | #2 Work | | | | #4 |\n| 4 | #4 Work | | | | None |\n";
    let mut two = issue(2, &[]);
    two["blockedBy"] = json!({"nodes":[],"totalCount":0,"pageInfo":{"hasNextPage":false}});
    let mut four = issue(4, &[]);
    four["blockedBy"] = json!({"nodes":[{"repository":{"nameWithOwner":REPO},"number":2,
        "state":"OPEN","stateReason":null}],"totalCount":1,"pageInfo":{"hasNextPage":false}});
    for (source, expected) in [
        (DependencySource::Table, json!([4])),
        (DependencySource::Native, json!([2])),
        (DependencySource::Merged, json!([])),
    ] {
        let mut config = table();
        config.backlog.dependency_source = source;
        let mut responses = vec![backlog(rows)];
        if source != DependencySource::Table {
            responses.push(repository(
                json!({"owner":{"__typename":"User"},"issues":{"nodes":[]}}),
            ));
        }
        responses.push(inventory(&[]));
        responses.push(repository(json!({"i2":two,"i4":four})));
        let client = check_client(responses);
        let result = client.backlog_capacity(REPO, 1, &config, 2).await.unwrap();
        assert_eq!(
            result.render_pretty().contains("cycle"),
            source == DependencySource::Merged
        );
        assert_eq!(serde_json::to_value(result).unwrap()["eligible"], expected);
    }
    two["labels"]["totalCount"] = json!(1);
    let client = check_client(vec![
        backlog(rows),
        inventory(&[]),
        repository(json!({"i2":two,"i4":four})),
    ]);
    let result = report(&client, 2).await;
    assert!(result["eligible_count"].is_null() && result["low_inventory"].is_null());
    assert_eq!(result["available_slots"], 2);
}

#[tokio::test]
async fn depth_limit_stops_dependency_reads_without_claiming_the_window_is_empty() {
    let mut rows = String::new();
    let mut responses = vec![];
    for n in 2..=15 {
        writeln!(rows, "| {n} | #{n} Work | | | | #{} |", n + 1).unwrap();
        responses.push(repository(json!({format!("i{n}"):issue(n,&[])})));
    }
    let client = check_client([vec![backlog(&rows), inventory(&[])], responses].concat());
    let result = report(&client, 1).await;
    assert!(result["eligible_count"].is_null());
    assert!(
        result["warnings"][0]
            .as_str()
            .unwrap()
            .contains("truncated")
    );
    assert_eq!(client.executor.calls.lock().unwrap().len(), 14);
}

#[tokio::test]
async fn capacity_matches_tier3_with_live_closures_labels_and_branch_only_linkage() {
    use crate::agent_adapter::scan_document;
    use crate::prerequisites::PrerequisiteResolver;
    use fabrica_core::agent::{find_open_linked_pr, is_issue_eligible_for_tier3_claim};
    use fabrica_core::backlog::{BacklogTarget, parse_backlog_document};
    use fabrica_core::telemetry::NoopTelemetrySink;

    let rows = "\
| 2 | #2 Work | | | Ready | #6 |
| 22 | #22 Work | | | Ready | None |
| 4 | #4 Work | | | Ready | None |
| 5 | #5 Work | | | Blocked | #7 |
| 8 | #8 Work | | `@owner` | | None |
";
    let mut pr = pending::pr();
    pr["closingIssuesReferences"] =
        json!({"nodes":[],"totalCount":0,"pageInfo":{"hasNextPage":false}});
    let open = json!({"i2":issue(2,&[]),"i22":issue(22,&[]),"i4":issue(4,&["Needs-Triage"]),
        "i5":issue(5,&[]),"i8":issue(8,&[])});
    let closed = json!({"i6":{"__typename":"Issue","number":6,"state":"CLOSED","stateReason":"NOT_PLANNED"},
        "i7":{"__typename":"Issue","number":7,"state":"CLOSED","stateReason":null}});
    let client = check_client(vec![
        backlog(rows),
        inventory(&[pr.clone()]),
        repository(open.clone()),
        repository(closed.clone()),
    ]);
    let result = report(&client, 5).await;

    let mut all = open.clone();
    all.as_object_mut()
        .unwrap()
        .extend(closed.as_object().unwrap().clone());
    let tier3 = check_client(vec![http_200_with_headers(
        "",
        &json!({"data":{"repository":all}}).to_string(),
    )]);
    let resolver = PrerequisiteResolver::new(
        &tier3,
        REPO,
        &BacklogTarget::Issue { issue_number: 1 },
        &NoopTelemetrySink,
        CorrelationContext::default(),
    )
    .with_dependency_source(DependencySource::Table);
    let doc = parse_backlog_document(&format!("{HEADER}{rows}"), Some(REPO)).unwrap();
    let scan = scan_document(resolver, &doc).await.unwrap();
    let prs =
        [
            super::super::pending::parse_pr(
                &pr,
                REPO,
                3,
                fabrica_core::delivery::NativeFields::None,
            )
            .unwrap()
            .pr,
        ];
    let mut expected = vec![];
    for item in scan.eligible_items {
        let n = item.issue_number;
        let live = crate::agent_adapter::map_issue(serde_json::from_value(json!({
            "number":n,"title":"Work","state":"open","labels":open[format!("i{n}")]["labels"]["nodes"],"assignees":[]
        })).unwrap());
        if is_issue_eligible_for_tier3_claim(&live)
            && find_open_linked_pr(&prs, n, REPO, Some(1), &table().trusted_actor_policy(""))
                .is_none()
        {
            expected.push(n);
        }
    }
    assert_eq!(expected, [5]);
    assert_eq!(result["eligible"], json!(expected));
    assert_eq!(result["first_eligible_rank"], 4);
}
