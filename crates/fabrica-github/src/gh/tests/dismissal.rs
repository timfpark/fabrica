use super::*;
use crate::agent_adapter::GitHubAgentAdapter;
use fabrica_core::agent::GitHubAgentPort;
use fabrica_core::convergence::{ReviewDismissalOutcome as Outcome, ReviewDismissalRequest};
use fabrica_core::marker::TrustedActorPolicy;
use serde_json::json;

const OLD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const HEAD: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const ORIGINAL: &str = "first[bot]";
const SUBSTITUTE: &str = "second[bot]";
const NEXT_PAGE: &str = "ETag: \"first\"\r\nLink: <https://api.github.com/repos/example/repo/pulls/7/reviews?per_page=100&page=2>; rel=\"next\"\r\n";

fn request() -> ReviewDismissalRequest {
    ReviewDismissalRequest {
        review_id: 41,
        original_reviewer: ORIGINAL.into(),
        review_sha: OLD.into(),
        approval_id: 52,
        substitute_reviewer: SUBSTITUTE.into(),
        head_sha: HEAD.into(),
        reason: "Corrected on re-review".into(),
    }
}

fn review(id: u64, login: &str, state: &str, sha: &str) -> serde_json::Value {
    json!({
        "id": id, "user": {"login": login, "type": "Bot"}, "state": state,
        "commit_id": sha, "submitted_at": format!("2026-01-01T12:00:{id:02}Z")
    })
}

fn snapshot(state: &str) -> Vec<GhCommandOutput> {
    vec![
        http_200_with_headers(
            NEXT_PAGE,
            &json!([review(41, ORIGINAL, state, OLD)]).to_string(),
        ),
        http_200_with_headers(
            "",
            &json!([review(52, SUBSTITUTE, "APPROVED", HEAD)]).to_string(),
        ),
        http_200_with_headers(
            "",
            &json!({
                "number": 7, "state": "open", "title": "Fix", "user": {"login": "author"},
                "head": {"sha": HEAD, "ref": "fix"},
                "base": {"sha": OLD, "ref": "main", "repo": {"full_name": "example/repo"}}
            })
            .to_string(),
        ),
    ]
}

async fn dismiss(responses: Vec<GhCommandOutput>, expected: Outcome) -> Vec<MockCall> {
    let client = Arc::new(check_client(responses));
    let adapter = GitHubAgentAdapter::new(client.clone());
    let policy = TrustedActorPolicy::new(SUBSTITUTE, [ORIGINAL]);
    let outcome = adapter
        .dismiss_pr_review("example/repo", 7, &request(), &policy)
        .await
        .unwrap();
    assert_eq!(outcome, expected);
    assert!(client.executor.responses.lock().unwrap().is_empty());
    let calls = std::mem::take(&mut *client.executor.calls.lock().unwrap());
    assert!(calls.iter().all(|call| {
        !call
            .args
            .iter()
            .any(|arg| arg.starts_with("If-None-Match:"))
    }));
    calls
}

#[tokio::test]
async fn dismisses_only_the_named_review_with_audit_and_two_complete_reads() {
    let mut responses = snapshot("CHANGES_REQUESTED");
    responses.push(http_200_with_headers(
        "",
        r#"{"id":41,"state":"DISMISSED"}"#,
    ));
    responses.extend(snapshot("DISMISSED"));
    let calls = dismiss(responses, Outcome::Verified).await;
    assert_eq!(calls.len(), 7);
    assert_eq!(calls[3].args[3], "PUT");
    assert_eq!(
        calls[3].args[4],
        "/repos/example/repo/pulls/7/reviews/41/dismissals"
    );
    let body = check_body(&calls[3]);
    assert_eq!(body["event"], "DISMISS");
    let message = body["message"].as_str().unwrap();
    for field in [
        ORIGINAL,
        SUBSTITUTE,
        "41",
        "52",
        OLD,
        HEAD,
        "Corrected on re-review",
    ] {
        assert!(message.contains(field), "missing {field}");
    }
    for read in [&calls[..3], &calls[4..]] {
        assert!(read.iter().all(|call| call.args[3] == "GET"));
        assert!(read[0].args[4].ends_with("/pulls/7/reviews?per_page=100"));
        assert!(read[1].args[4].ends_with("/pulls/7/reviews?per_page=100&page=2"));
        assert!(read[2].args[4].ends_with("/pulls/7"));
    }
}

#[tokio::test]
async fn rejects_incomplete_audit_or_untrusted_reviewer_before_io() {
    let client = check_client(vec![]);
    let policy = TrustedActorPolicy::new(SUBSTITUTE, [ORIGINAL]);
    for invalid in [
        ReviewDismissalRequest {
            reason: "  ".into(),
            ..request()
        },
        ReviewDismissalRequest {
            original_reviewer: "outsider[bot]".into(),
            ..request()
        },
        ReviewDismissalRequest {
            substitute_reviewer: ORIGINAL.into(),
            ..request()
        },
        ReviewDismissalRequest {
            approval_id: 41,
            ..request()
        },
    ] {
        assert!(matches!(
            client
                .dismiss_pr_review("example/repo", 7, &invalid, &policy)
                .await,
            Err(GhError::InvalidReviewDismissal(_))
        ));
    }
}

#[tokio::test]
async fn cleared_or_stale_reviews_never_trigger_a_write_or_retarget() {
    dismiss(snapshot("DISMISSED"), Outcome::AlreadySuperseded).await;
    for (login, state, expected) in [
        (ORIGINAL, "APPROVED", Outcome::AlreadySuperseded),
        (ORIGINAL, "CHANGES_REQUESTED", Outcome::Stale),
        (SUBSTITUTE, "DISMISSED", Outcome::Stale),
    ] {
        let mut responses = snapshot("CHANGES_REQUESTED");
        responses[1] = http_200_with_headers(
            "",
            &json!([
                review(52, SUBSTITUTE, "APPROVED", HEAD),
                review(53, login, state, HEAD)
            ])
            .to_string(),
        );
        dismiss(responses, expected).await;
    }
    let mut moved = snapshot("CHANGES_REQUESTED");
    moved[2].stdout = moved[2].stdout.replace(HEAD, OLD);
    dismiss(moved, Outcome::Stale).await;

    for (page, row) in [
        (0, review(42, ORIGINAL, "CHANGES_REQUESTED", OLD)),
        (0, review(41, "other", "CHANGES_REQUESTED", OLD)),
        (1, review(53, SUBSTITUTE, "APPROVED", HEAD)),
        (1, review(52, SUBSTITUTE, "APPROVED", OLD)),
        (1, review(52, "other", "APPROVED", HEAD)),
    ] {
        let mut responses = snapshot("CHANGES_REQUESTED");
        let headers = if page == 0 { NEXT_PAGE } else { "" };
        responses[page] = http_200_with_headers(headers, &json!([row]).to_string());
        dismiss(responses, Outcome::Stale).await;
    }
}

#[tokio::test]
async fn incomplete_decisive_metadata_cannot_establish_the_latest_review() {
    let mut responses = snapshot("CHANGES_REQUESTED");
    let mut newer = review(53, ORIGINAL, "CHANGES_REQUESTED", HEAD);
    newer["user"] = serde_json::Value::Null;
    responses[1] = http_200_with_headers(
        "",
        &json!([review(52, SUBSTITUTE, "APPROVED", HEAD), newer]).to_string(),
    );
    dismiss(responses, Outcome::Stale).await;
}

#[tokio::test]
async fn reconciles_denial_and_interrupted_writes_without_replay() {
    for (write, after, expected) in [
        (
            forbidden_response("", "{}"),
            "CHANGES_REQUESTED",
            Outcome::DeniedOrUnsupported {
                status_code: Some(403),
            },
        ),
        (
            GhCommandOutput {
                status_code: 1,
                stdout: String::new(),
                stderr: "connection lost".into(),
            },
            "DISMISSED",
            Outcome::Verified,
        ),
        (
            pr_rejected(502, "Bad Gateway"),
            "CHANGES_REQUESTED",
            Outcome::Unknown,
        ),
        (
            forbidden_response("Retry-After: 1\r\n", "{}"),
            "CHANGES_REQUESTED",
            Outcome::Unknown,
        ),
        (
            http_200_with_headers("", r#"{"id":41,"state":"DISMISSED"}"#),
            "CHANGES_REQUESTED",
            Outcome::Unknown,
        ),
    ] {
        let mut responses = snapshot("CHANGES_REQUESTED");
        responses.push(write);
        responses.extend(snapshot(after));
        let calls = dismiss(responses, expected).await;
        assert_eq!(calls.iter().filter(|call| call.args[3] != "GET").count(), 1);
    }
}

#[tokio::test]
async fn incomplete_post_read_cannot_verify_even_a_dismissed_first_page() {
    let mut responses = snapshot("CHANGES_REQUESTED");
    responses.push(http_200_with_headers(
        "",
        r#"{"id":41,"state":"DISMISSED"}"#,
    ));
    responses.push(snapshot("DISMISSED").remove(0));
    responses.push(http_200_with_headers("", "invalid"));
    dismiss(responses, Outcome::Unknown).await;
}
