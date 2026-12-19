use super::*;
use crate::agent_adapter::GitHubAgentAdapter;
use fabrica_core::agent::GitHubAgentPort;
use serde_json::{Value, json};

const REPO: &str = "example/demo";

fn response(data: &Value) -> GhCommandOutput {
    http_200_with_headers("", &data.to_string())
}

fn checks(sha: &str) -> Value {
    json!({"total_count":1,"check_runs":[{"id":12,"head_sha":sha,"name":"build",
        "app":{"id":5,"slug":"github-actions"},"check_suite":{"id":31},
        "status":"completed","conclusion":"failure",
        "details_url":"https://github.com/example/demo/actions/runs/41/job/22"}]})
}

#[tokio::test]
async fn ejection_rejects_same_named_checks_on_another_sha_and_incomplete_pages() {
    let sha = "a".repeat(40);
    let mut short = checks(&sha);
    short["total_count"] = json!(2);
    let adapter = GitHubAgentAdapter::new(Arc::new(check_client(vec![
        response(&checks(&"b".repeat(40))),
        response(&short),
        response(&checks(&sha)),
        response(&json!({"sha":"b".repeat(40),"total_count":0,"statuses":[]})),
        response(&checks(&sha)),
    ])));
    for statuses in [false, false, true] {
        assert!(adapter.delivery_checks(REPO, &sha, statuses).await.is_err());
    }
    let results = adapter.delivery_checks(REPO, &sha, false).await.unwrap();
    assert_eq!(results[0].check.run_id, Some(41));
    assert_eq!(results[0].suite_id, Some(31));
}

fn run(sha: &str) -> Value {
    json!({"id":41,"head_sha":sha,"check_suite_id":31,"workflow_id":4,
        "event":"merge_group","run_attempt":3,"status":"completed","conclusion":"failure",
        "repository":{"full_name":REPO},"head_branch":"gh-readonly-queue/main/pr-23-x",
        "html_url":"https://github.com/example/demo/actions/runs/41"})
}

fn job(sha: &str, id: u64, attempt: u32) -> Value {
    json!({"id":id,"run_id":41,"run_attempt":attempt,"head_sha":sha,
        "name":"build","status":"completed","conclusion":"failure",
        "check_run_url":format!("https://api.github.com/repos/{REPO}/check-runs/{}",id-10)})
}

#[tokio::test]
async fn ejection_pages_actual_attempt_jobs_and_redacts_job_logs() {
    let sha = "d".repeat(40);
    let path = format!("/repos/{REPO}/actions/runs/41/attempts/3/jobs?per_page=100");
    let client = Arc::new(check_client(vec![
        response(&run(&sha)),
        http_200_with_headers(
            &format!("Link: <https://api.github.com{path}&page=2>; rel=\"next\"\r\n"),
            &json!({"total_count":2,"jobs":[job(&sha,21,3)]}).to_string(),
        ),
        response(&json!({"total_count":2,"jobs":[job(&sha,22,3)]})),
        GhCommandOutput {
            status_code: 0,
            stdout: "Authorization: Bearer synthetic-value\nfailed".into(),
            stderr: String::new(),
        },
    ]));
    let adapter = GitHubAgentAdapter::new(client.clone());
    let evidence = adapter.delivery_run(REPO, &sha, 41).await.unwrap();
    assert_eq!(evidence.attempt, 3);
    assert_eq!(evidence.jobs[1].check_id, 12);
    let logs = adapter.delivery_job_log(REPO, 22).await.unwrap();
    assert!(!logs.contains("synthetic-value"));
    assert!(logs.ends_with("failed"));
    let calls = client.executor.calls.lock().unwrap();
    assert!(calls[1].args.contains(&path));
    assert!(
        calls[3]
            .args
            .contains(&format!("/repos/{REPO}/actions/jobs/22/logs"))
    );
}

#[tokio::test]
async fn ejection_matches_canonical_job_urls_for_mixed_case_repository_input() {
    let sha = "d".repeat(40);
    let adapter = GitHubAgentAdapter::new(Arc::new(check_client(vec![
        response(&run(&sha)),
        response(&json!({"total_count":1,"jobs":[job(&sha,22,3)]})),
    ])));
    let evidence = adapter
        .delivery_run("Example/Demo", &sha, 41)
        .await
        .unwrap();
    assert_eq!(evidence.jobs[0].check_id, 12);
}

#[tokio::test]
async fn ejection_rejects_other_runs_stale_jobs_and_partial_attempts() {
    let sha = "d".repeat(40);
    let adapter = GitHubAgentAdapter::new(Arc::new(check_client(vec![
        response(&run(&"c".repeat(40))),
        response(&run(&sha)),
        response(&json!({"total_count":1,"jobs":[job(&sha,22,2)]})),
        response(&run(&sha)),
        response(&json!({"total_count":2,"jobs":[job(&sha,22,3)]})),
    ])));
    for _ in 0..3 {
        assert!(adapter.delivery_run(REPO, &sha, 41).await.is_err());
    }
}
