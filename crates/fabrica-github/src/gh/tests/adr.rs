use super::*;
use serde_json::{Value, json};

const REPO: &str = "example/demo";

fn index(numbers: &[u64], total: usize, more: bool) -> GhCommandOutput {
    let nodes: Vec<_> = numbers.iter().map(|number| json!({
        "number":number, "baseRefName":"trunk", "headRefOid":"b".repeat(40), "changedFiles":2
    })).collect();
    http_200_with_headers(
        "",
        &json!({"data":{"repository":{
            "nameWithOwner": REPO,
            "defaultBranchRef":{"name":"trunk","target":{"oid":"a".repeat(40)}},
            "pullRequests":{"totalCount":total,"nodes":nodes,
                "pageInfo":{"hasNextPage":more,"endCursor":"next"}}
        }}})
        .to_string(),
    )
}

fn tree(paths: &Value) -> GhCommandOutput {
    http_200_with_headers("", &json!({"truncated":false,"tree":paths}).to_string())
}

fn trees() -> Vec<GhCommandOutput> {
    vec![
        tree(&json!([{"path":"docs","type":"tree","sha":"c".repeat(40)}])),
        tree(&json!([{"path":"adrs","type":"tree","sha":"d".repeat(40)}])),
        tree(&json!([{"path":"0036-previous.md","type":"blob","sha":"e".repeat(40)}])),
    ]
}

#[tokio::test]
async fn adr_pages_skip_self_and_edits_and_verify_the_same_heads() {
    let mut responses = vec![index(&[10], 2, true), index(&[11], 2, false)];
    responses.extend(trees());
    responses.extend([
        http_200_with_headers("Link: <https://api.github.com/repos/example/demo/pulls/11/files?per_page=100&page=2>; rel=\"next\"\r\n",
            r#"[{"filename":"docs/adrs/0035-older.md","status":"modified"}]"#),
        http_200_with_headers("", r#"[{"filename":"docs/adrs/0037-other.md","status":"added"}]"#),
        index(&[10], 2, true), index(&[11], 2, false),
    ]);
    let client = check_client(responses);
    let live = client
        .adr_allocations(REPO, "trunk", Some(10))
        .await
        .unwrap();
    assert_eq!(live.merged, BTreeSet::from([36]));
    assert_eq!(live.open, [(37, 11)]);
    assert_eq!(client.executor.calls.lock().unwrap().len(), 9);
}

#[tokio::test]
async fn adr_incomplete_evidence_is_never_a_free_number() {
    let mut drift = vec![index(&[], 0, false)];
    drift.extend(trees());
    let mut advanced = index(&[], 0, false);
    advanced.stdout = advanced.stdout.replace(&"a".repeat(40), &"f".repeat(40));
    drift.push(advanced);
    let mut partial = vec![index(&[11], 1, false)];
    partial.extend(trees());
    partial.push(http_200_with_headers(
        "",
        r#"[{"filename":"x","status":"added"}]"#,
    ));
    for responses in [
        drift,
        vec![index(&[11], 2, false)],
        vec![index(&[11], 101, true)],
        vec![
            index(&[11], 1, false),
            http_200_with_headers("", r#"{"truncated":true,"tree":[]}"#),
        ],
        partial,
    ] {
        assert!(
            check_client(responses)
                .adr_allocations(REPO, "trunk", None)
                .await
                .is_err()
        );
    }
}
