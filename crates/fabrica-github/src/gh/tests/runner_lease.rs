use super::*;
use crate::runner_lease::GitHubRunnerLeaseAdapter;
use fabrica_core::config::LocksConfig;
use fabrica_core::runner_lease::{
    DEFAULT_TTL_SECONDS, RunnerLease, RunnerLeaseError, RunnerLeaseIdentity, RunnerLeaseMetadata,
    runner_lease_ref,
};
use serde_json::json;

const STAMP: &str = "2026-12-13T19:00:00Z";
const REPO: &str = "example/demo";
const AGENT: &str = "pool[bot]";

fn identity() -> RunnerLeaseIdentity {
    RunnerLeaseIdentity {
        agent: AGENT.into(),
        repo: REPO.into(),
        run_id: "run-1".into(),
        holder_host: "pod-1".into(),
        pid: 42,
    }
}

fn response(status: u16, body: &str) -> GhCommandOutput {
    GhCommandOutput {
        status_code: i32::from(status >= 400),
        stdout: format!("HTTP/2.0 {status} Response\r\n\r\n{body}"),
        stderr: String::new(),
    }
}

fn commit(sha: &str, date: &str, message: &str) -> GhCommandOutput {
    response(
        201,
        &json!({"sha": sha, "message": message, "committer":{"date":date}}).to_string(),
    )
}

fn acquisition(status: u16) -> Vec<GhCommandOutput> {
    vec![
        http_200_with_headers("", r#"{"commit":{"tree":{"sha":"tree"}}}"#),
        commit("initial", STAMP, ""),
        response(status, "{}"),
    ]
}

fn adapter(client: &Arc<GhClient<MockGhExecutor>>) -> GitHubRunnerLeaseAdapter<MockGhExecutor> {
    GitHubRunnerLeaseAdapter::new(
        client.clone(),
        "trunk",
        &LocksConfig::default(),
        DEFAULT_TTL_SECONDS,
    )
}

#[tokio::test]
async fn runner_refs_isolate_repositories_and_agent_identities() {
    let client = Arc::new(check_client(
        (0..3).flat_map(|_| acquisition(201)).collect(),
    ));
    let adapter = adapter(&client);
    for (repo, agent) in [(REPO, AGENT), ("example/other", AGENT), (REPO, "peer[bot]")] {
        let holder = RunnerLeaseIdentity {
            repo: repo.into(),
            agent: agent.into(),
            ..identity()
        };
        adapter.acquire(&holder).await.unwrap();
    }
    let calls = client.executor.calls.lock().unwrap();
    let keys: std::collections::HashSet<_> = calls
        .as_chunks::<3>()
        .0
        .iter()
        .map(|batch| {
            (
                batch[2].args[4].clone(),
                check_body(&batch[2])["ref"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert_eq!(keys.len(), 3);
}

#[tokio::test(start_paused = true)]
async fn immediate_reclaim_needs_matching_dead_local_run_and_pid() {
    for (run, pid, recover) in [
        ("other-run", 42, true),
        ("other-run", 41, false),
        ("different", 42, false),
    ] {
        let mut replies = contention(STAMP);
        if recover {
            replies.extend([
                response(200, r#"{"object":{"sha":"other"}}"#),
                response(204, ""),
                commit("fresh", STAMP, ""),
                response(201, "{}"),
            ]);
        }
        let client = Arc::new(check_client(replies));
        let backend = adapter(&client).with_dead_local_holder(run.into(), pid);
        let mut replacement = identity();
        replacement.pid = 43;
        let result = backend.acquire(&replacement).await;
        if recover {
            assert!(result.is_ok());
        } else {
            assert!(matches!(result, Err(RunnerLeaseError::Contended(_))));
        }
    }
}

#[tokio::test]
async fn acquires_orphan_renews_by_fast_forward_and_releases_latest_sha() {
    let mut replies = acquisition(201);
    replies.extend([
        commit("renewed", "2026-12-13T19:01:00Z", ""),
        response(200, r#"{"object":{"sha":"renewed"}}"#),
        response(200, r#"{"object":{"sha":"renewed"}}"#),
        response(204, ""),
    ]);
    let client = Arc::new(check_client(replies));
    let adapter = adapter(&client);
    let mut lease = adapter.acquire(&identity()).await.unwrap();
    adapter.renew(&mut lease).await.unwrap();
    assert_eq!(
        lease.as_ref().expires_at,
        "2026-12-13T19:04:00Z".parse::<DateTime<Utc>>().unwrap()
    );
    assert!(adapter.release(lease).await.unwrap());

    let calls = client.executor.calls.lock().unwrap();
    let name = runner_lease_ref(AGENT);
    let path = name.strip_prefix("refs/").unwrap();
    assert_eq!(calls[0].args[4], "/repos/example/demo/commits/trunk");
    let first = check_body(&calls[1]);
    assert_eq!(first["parents"], json!([]));
    assert_eq!(first["tree"], "tree");
    assert!(first.get("committer").is_none() && first.get("author").is_none());
    assert_eq!(calls[2].args[3], "POST");
    assert_eq!(check_body(&calls[2]), json!({"ref":name,"sha":"initial"}));
    let next = check_body(&calls[3]);
    assert_eq!(next["parents"], json!(["initial"]));
    let parse = |body: &serde_json::Value| {
        RunnerLeaseMetadata::parse_message(body["message"].as_str().unwrap(), REPO, AGENT).unwrap()
    };
    let (before, after) = (parse(&first), parse(&next));
    assert_eq!(before.lease_id, after.lease_id);
    assert_eq!(before.acquired_at, after.acquired_at);
    assert_eq!(after.holder, identity());
    assert_eq!(calls[4].args[3], "PATCH");
    assert_eq!(calls[4].args[4], format!("/repos/{REPO}/git/refs/{path}"));
    assert_eq!(
        check_body(&calls[4]),
        json!({"sha":"renewed","force":false})
    );
    assert_eq!(calls[5].args[4], format!("/repos/{REPO}/git/ref/{path}"));
    assert_eq!(calls[6].args[3], "DELETE");
    assert_eq!(calls[6].args[4], calls[4].args[4]);
}

#[tokio::test]
async fn rejected_renewal_loses_ownership_and_never_deletes_a_successor() {
    for status in [422, 404] {
        let mut replies = acquisition(201);
        replies.extend([
            commit("renewed", STAMP, ""),
            response(status, "{}"),
            response(200, r#"{"object":{"sha":"successor"}}"#),
        ]);
        let client = Arc::new(check_client(replies));
        let adapter = adapter(&client);
        let mut lease = adapter.acquire(&identity()).await.unwrap();
        assert!(matches!(
            adapter.renew(&mut lease).await,
            Err(RunnerLeaseError::OwnershipLost)
        ));
        assert!(!adapter.release(lease).await.unwrap());
    }
}

fn contention(date: &str) -> Vec<GhCommandOutput> {
    let mut replies = acquisition(422);
    let mut other = identity();
    other.run_id = "other-run".into();
    let message = RunnerLeaseMetadata::new(other, "other-lease".into(), DateTime::UNIX_EPOCH, 180)
        .format_message();
    replies.extend([
        http_200_with_headers("", r#"{"object":{"sha":"other"}}"#),
        response(
            200,
            &json!({"sha":"other","message":message,"committer":{"date":date}}).to_string(),
        ),
    ]);
    replies
}

#[tokio::test]
async fn contention_reports_holder_and_server_expiry_not_message_timestamps() {
    let client = Arc::new(check_client(contention("2026-12-13T18:56:55Z")));
    let Err(RunnerLeaseError::Contended(active)) = adapter(&client).acquire(&identity()).await
    else {
        panic!("lease remains protected at the exact grace boundary");
    };
    assert_eq!(active.metadata.unwrap().holder.run_id, "other-run");
    assert_eq!(
        active.expires_at,
        "2026-12-13T18:59:55Z".parse::<DateTime<Utc>>().unwrap()
    );
}

#[tokio::test(start_paused = true)]
async fn expired_takeover_rechecks_sha_before_delete_and_retries_with_fresh_orphan() {
    for changed in [false, true] {
        let mut replies = contention("2026-12-13T18:56:54Z");
        if changed {
            replies.push(response(200, r#"{"object":{"sha":"successor"}}"#));
        } else {
            replies.push(response(200, r#"{"object":{"sha":"other"}}"#));
            replies.push(response(204, ""));
        }
        replies.extend([commit("fresh", STAMP, ""), response(201, "{}")]);
        let client = Arc::new(check_client(replies));
        adapter(&client).acquire(&identity()).await.unwrap();
        let calls = client.executor.calls.lock().unwrap();
        assert_eq!(calls[5].args[3], "GET");
        assert_eq!(
            calls.iter().filter(|c| c.args[3] == "DELETE").count(),
            usize::from(!changed)
        );
        assert_eq!(check_body(&calls[calls.len() - 2])["parents"], json!([]));
        assert_eq!(check_body(calls.last().unwrap())["sha"], "fresh");
    }
}

#[tokio::test]
async fn disappearing_holder_retries_only_within_the_acquisition_budget() {
    let mut replies = acquisition(422);
    replies.extend([
        response(404, "{}"),
        commit("retry", STAMP, ""),
        response(422, "{}"),
        response(200, r#"{"object":{"sha":"other"}}"#),
        response(404, "{}"),
    ]);
    let client = Arc::new(check_client(replies));
    let locks = LocksConfig {
        max_acquire_attempts: 2,
        ..Default::default()
    };
    let adapter =
        GitHubRunnerLeaseAdapter::new(client.clone(), "trunk", &locks, DEFAULT_TTL_SECONDS);
    assert!(matches!(
        adapter.acquire(&identity()).await,
        Err(RunnerLeaseError::AcquireExhausted)
    ));
    assert!(client.executor.responses.lock().unwrap().is_empty());
}

#[tokio::test]
async fn missing_server_clock_and_ambiguous_delete_fail_closed() {
    let mut replies = contention("2026-12-13T18:00:00Z");
    replies[3] = response(200, r#"{"object":{"sha":"other"}}"#);
    let client = Arc::new(check_client(replies));
    assert!(matches!(
        adapter(&client).acquire(&identity()).await,
        Err(RunnerLeaseError::MissingServerDate)
    ));

    let mut replies = acquisition(201);
    replies.extend([
        response(200, r#"{"object":{"sha":"initial"}}"#),
        response(503, "{}"),
    ]);
    let client = Arc::new(check_client(replies));
    let adapter = adapter(&client);
    let lease = adapter.acquire(&identity()).await.unwrap();
    assert!(adapter.release(lease).await.is_err());
}
