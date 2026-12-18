use super::{MalformedWebhook, normalize_webhook};
use chrono::{DateTime, Utc};
use fabrica_core::webhook::{GitHubWakeup, ReviewState, TimelineChange, WebhookReceipt};
use serde_json::{Value, json};

const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";
const MERGE: &str = "fedcba9876543210fedcba9876543210fedcba98";
const UPDATED: &str = "2026-05-02T10:09:00Z";
const CLOSED: &str = "2026-05-02T10:08:00Z";

fn delivery(action: &str, mut fields: Value) -> Value {
    fields["action"] = json!(action);
    fields["installation"] = json!({"id": 21});
    fields["repository"] = json!({"id": 31, "full_name": "sample/widget"});
    fields["sender"] = json!({"login":"sender"});
    fields["authorization"] = json!("AUTH_SENTINEL");
    fields["signature"] = json!("MAC_SENTINEL");
    fields
}

fn decode(event: &str, body: &Value) -> Result<Option<WebhookReceipt>, MalformedWebhook> {
    let result = normalize_webhook(event, &serde_json::to_vec(body).unwrap());
    let mut retained = format!("{result:?}");
    match &result {
        Ok(Some(receipt)) => {
            retained.push_str(&serde_json::to_string(receipt).unwrap());
            retained.push_str(&serde_json::to_string(&receipt.wakeup).unwrap());
        }
        Err(err) => retained.push_str(&err.to_string()),
        Ok(None) => {}
    }
    for marker in [
        "ISSUE_SENTINEL",
        "COMMENT_SENTINEL",
        "REVIEW_SENTINEL",
        "OUTPUT_SENTINEL",
        "AUTH_SENTINEL",
        "MAC_SENTINEL",
        "PR_SENTINEL",
    ] {
        assert!(!retained.contains(marker), "retained {marker}");
    }
    result
}

fn accepted(event: &str, action: &str, fields: Value) -> WebhookReceipt {
    decode(event, &delivery(action, fields)).unwrap().unwrap()
}

#[test]
fn subscriptions_emit_only_explicit_wakeup_keys() {
    let issue = json!({"v":1,"repo":"sample/widget","kind":"discovery","issue":5});
    let pr = json!({"v":1,"repo":"sample/widget","kind":"discovery","pr":7});
    let head = json!({"v":1,"repo":"sample/widget","kind":"discovery","pr":7,"head_sha":HEAD});
    let ci = json!({"v":1,"repo":"sample/widget","kind":"ci","pr":7,"head_sha":HEAD});
    for (event, action, fields, expected) in [
        (
            "issues",
            "edited",
            json!({"issue":{"number":5,"body":"ISSUE_SENTINEL",
            "labels":[{"name":"fabrica:backlog"}]},"changes":{"body":{"from":"ISSUE_SENTINEL"}}}),
            issue.clone(),
        ),
        (
            "issue_comment",
            "created",
            json!({"issue":{"number":5},
            "comment":{"body":"/fabrica approve-split COMMENT_SENTINEL"}}),
            issue.clone(),
        ),
        (
            "issue_comment",
            "edited",
            json!({"issue":{"number":5,"body":"ISSUE_SENTINEL"},
            "comment":{"body":"COMMENT_SENTINEL"}}),
            issue,
        ),
        (
            "issue_comment",
            "deleted",
            json!({"issue":{"number":7,"pull_request":{}},
            "comment":{"body":"COMMENT_SENTINEL"}}),
            pr,
        ),
        (
            "pull_request",
            "synchronize",
            json!({"number":7,"pull_request":{"number":7,
            "body":"PR_SENTINEL","head":{"sha":HEAD,"repo":{"full_name":"fork/widget"}}}}),
            head.clone(),
        ),
        (
            "pull_request_review",
            "dismissed",
            json!({"pull_request":{"number":7,"head":{"sha":HEAD}},
            "review":{"body":"REVIEW_SENTINEL","commit_id":MERGE}}),
            head,
        ),
        (
            "check_run",
            "completed",
            json!({"check_run":{"name":"build","head_sha":HEAD,
            "output":{"summary":"OUTPUT_SENTINEL"},"pull_requests":[{"number":7}]}}),
            ci.clone(),
        ),
        (
            "check_suite",
            "completed",
            json!({"check_suite":{"head_sha":HEAD,"pull_requests":[{"number":7}]}}),
            ci.clone(),
        ),
        (
            "workflow_run",
            "completed",
            json!({"workflow_run":{"head_sha":HEAD,"pull_requests":[{"number":7}]}}),
            ci,
        ),
        (
            "workflow_run",
            "completed",
            json!({"workflow_run":{"head_branch":"issue/77-example","pull_requests":[]}}),
            json!({"v":1,"repo":"sample/widget","kind":"ci"}),
        ),
        (
            "check_suite",
            "completed",
            json!({"check_suite":{"head_sha":HEAD,"pull_requests":[{"number":7},{"number":8}]}}),
            json!({"v":1,"repo":"sample/widget","kind":"ci","head_sha":HEAD}),
        ),
        (
            "check_run",
            "completed",
            json!({"check_run":{"name":"build","head_sha":HEAD,
                "pull_requests":[{"number":7,"base":{"repo":{"id":44}}}]}}),
            json!({"v":1,"repo":"sample/widget","kind":"ci","head_sha":HEAD}),
        ),
    ] {
        let receipt = accepted(event, action, fields);
        assert_eq!(receipt.installation_id.get(), 21);
        assert_eq!(receipt.repository_id.get(), 31);
        assert_eq!(serde_json::to_value(receipt.event).unwrap(), event);
        assert_eq!(serde_json::to_value(receipt.action).unwrap(), action);
        assert_eq!(receipt.facts, []);
        assert!(!receipt.requires_refresh);
        assert_eq!(
            serde_json::to_value(&receipt.wakeup).unwrap(),
            expected,
            "{event}"
        );
        assert_eq!(
            serde_json::from_value::<GitHubWakeup>(expected).unwrap(),
            receipt.wakeup
        );
    }
}

#[test]
fn no_work_requires_a_matching_delivery_shape() {
    let ping =
        json!({"zen":"synthetic ping","hook_id":12,"hook":{"config":{"secret":"AUTH_SENTINEL"}}});
    assert_eq!(decode("ping", &ping), Ok(None));
    assert!(decode("issues", &ping).is_err());
    for (event, action, fields) in [
        ("issues", "milestoned", json!({"issue":{"number":9}})),
        (
            "pull_request",
            "completed",
            json!({"pull_request":{"number":7}}),
        ),
        (
            "issue_comment",
            "pinned",
            json!({"issue":{"number":7},"comment":{}}),
        ),
        (
            "check_run",
            "completed",
            json!({"check_run":{"name":" FaBrIcA/peer-review "}}),
        ),
        (
            "check_run",
            "requested_action",
            json!({"check_run":{"name":"build"},"requested_action":{"identifier":"approve_merge"}}),
        ),
        ("check_suite", "requested", json!({"check_suite":{}})),
        ("workflow_run", "in_progress", json!({"workflow_run":{}})),
    ] {
        assert_eq!(
            decode(event, &delivery(action, fields)),
            Ok(None),
            "{event}"
        );
    }
}

#[test]
fn malformed_and_mismatched_deliveries_never_become_work_or_echo_input() {
    for (event, fields) in [
        ("ping", json!({"issue":{"number":1}})),
        ("issues", json!({"pull_request":{"number":7}})),
        (
            "issues",
            json!({"issue":{"number":1},"comment":{"body":"COMMENT_SENTINEL"}}),
        ),
        ("issue_comment", json!({"issue":{"number":1}})),
        ("issue_comment", json!({"issue":{"number":1},"comment":[]})),
        (
            "pull_request",
            json!({"pull_request":{"number":7},"review":{"body":"REVIEW_SENTINEL"}}),
        ),
        ("pull_request_review", json!({"pull_request":{"number":7}})),
        ("check_run", json!({"workflow_run":{}})),
        ("workflow_run", json!({"check_suite":{}})),
        ("check_suite", json!({"check_run":{"name":"build"}})),
        (
            "issues",
            json!({"issue":{"id":123,"body":"ISSUE_SENTINEL"}}),
        ),
        ("issues", json!({"issue":{"number":0}})),
        (
            "pull_request",
            json!({"number":8,"pull_request":{"number":7}}),
        ),
        (
            "pull_request",
            json!({"pull_request":{"number":7,"head":{"sha":"PR_SENTINEL"}}}),
        ),
    ] {
        assert_eq!(
            decode(event, &delivery("edited", fields)),
            Err(MalformedWebhook),
            "{event}"
        );
    }
    for (key, invalid) in [
        ("action", Value::Null),
        ("repository", json!({"id":31,"full_name":"AUTH_SENTINEL"})),
        ("installation", json!({"id":0})),
        ("repository", json!({"full_name":"owner/repo"})),
        ("issue", json!({"number":"ISSUE_SENTINEL"})),
    ] {
        let mut body = delivery("edited", json!({"issue":{"number":1}}));
        body[key] = invalid;
        assert_eq!(decode("issues", &body), Err(MalformedWebhook));
    }
    assert_eq!(
        normalize_webhook("issues", b"{\"AUTH_SENTINEL\""),
        Err(MalformedWebhook)
    );
}

#[test]
fn provisional_transitions_require_a_complete_refresh_of_the_original_thread() {
    for (event, action, change, time) in [
        (
            "issues",
            "labeled",
            TimelineChange::Labeled {
                name: "triage".into(),
            },
            UPDATED,
        ),
        (
            "pull_request",
            "unlabeled",
            TimelineChange::Unlabeled {
                name: "triage".into(),
            },
            UPDATED,
        ),
        ("issues", "closed", TimelineChange::Closed, CLOSED),
        (
            "pull_request",
            "reopened",
            TimelineChange::Reopened,
            UPDATED,
        ),
    ] {
        let mut fields = json!({"label":{"name":"triage"}});
        fields[if event == "issues" {
            "issue"
        } else {
            "pull_request"
        }] = json!({"number":9,"updated_at":UPDATED,"closed_at":CLOSED});
        let receipt = accepted(event, action, fields);
        assert!(receipt.requires_refresh);
        assert_eq!(receipt.facts.len(), 1);
        let fact = &receipt.facts[0];
        assert_eq!(fact.actor.as_deref(), Some("sender"));
        assert_eq!(fact.occurred_at, time.parse::<DateTime<Utc>>().unwrap());
        assert_eq!(fact.change, change);
        assert_eq!(fact.change.stable_id(), None);
    }
}

#[test]
fn closure_and_confirmed_merge_are_independent() {
    for (merged, merged_at, confirmed) in [
        (false, Value::Null, false),
        (false, json!(UPDATED), false),
        (true, Value::Null, false),
        (true, json!(UPDATED), true),
    ] {
        let receipt = accepted(
            "pull_request",
            "closed",
            json!({"pull_request":{
                "number":7,"closed_at":CLOSED,"merged":merged,"merged_at":merged_at,
                "merged_by":{"login":"merger"},"merge_commit_sha":MERGE,"head":{"sha":HEAD}
            }}),
        );
        assert!(receipt.requires_refresh);
        assert_eq!(receipt.facts[0].change, TimelineChange::Closed);
        assert_eq!(
            receipt.facts[0].occurred_at,
            CLOSED.parse::<DateTime<Utc>>().unwrap()
        );
        assert_eq!(receipt.facts.len(), if confirmed { 2 } else { 1 });
        if confirmed {
            let fact = &receipt.facts[1];
            assert_eq!(fact.occurred_at, UPDATED.parse::<DateTime<Utc>>().unwrap());
            assert_eq!(fact.actor.as_deref(), Some("merger"));
            assert_eq!(
                fact.change.stable_id().as_deref(),
                Some("snapshot:pr:7:merged")
            );
            assert!(
                matches!(&fact.change, TimelineChange::Merged { merge_commit_sha: Some(sha), .. } if sha == MERGE)
            );
        }
    }
}

#[test]
fn submitted_review_is_only_pr_timeline_evidence() {
    let receipt = accepted(
        "pull_request_review",
        "submitted",
        json!({
            "pull_request":{"number":7,"updated_at":UPDATED},
            "review":{"id":99,"state":"approved","submitted_at":CLOSED,"user":{"login":"reviewer"},
                "body":"REVIEW_SENTINEL","commit_id":MERGE}
        }),
    );
    assert_eq!(
        serde_json::to_value(&receipt.wakeup).unwrap(),
        json!({"v":1,"repo":"sample/widget","kind":"discovery","pr":7})
    );
    assert!(!receipt.requires_refresh);
    assert_eq!(receipt.facts.len(), 1);
    let fact = &receipt.facts[0];
    assert_eq!(fact.actor.as_deref(), Some("reviewer"));
    assert_eq!(fact.occurred_at, CLOSED.parse::<DateTime<Utc>>().unwrap());
    assert_eq!(fact.change.stable_id().as_deref(), Some("99"));
    assert!(matches!(
        fact.change,
        TimelineChange::Reviewed {
            state: ReviewState::Approved,
            ..
        }
    ));
}

#[test]
fn incomplete_evidence_requests_repair_without_inventing_milestones() {
    for (event, action, fields) in [
        (
            "issues",
            "closed",
            json!({"issue":{"number":7,"updated_at":UPDATED}}),
        ),
        (
            "issues",
            "unlabeled",
            json!({"issue":{"number":7,"updated_at":UPDATED}}),
        ),
        (
            "issues",
            "labeled",
            json!({"issue":{"number":7},"label":{"name":"triage"}}),
        ),
        (
            "pull_request",
            "closed",
            json!({"pull_request":{"number":7,"merged":true}}),
        ),
        (
            "pull_request_review",
            "submitted",
            json!({"pull_request":{"number":7},
            "review":{"user":{"login":"user"},"state":"approved","submitted_at":UPDATED}}),
        ),
        (
            "pull_request_review",
            "submitted",
            json!({"pull_request":{"number":7},
            "review":{"id":5,"state":"approved","user":{"login":"user"}}}),
        ),
    ] {
        let receipt = accepted(event, action, fields);
        assert!(receipt.requires_refresh);
        assert_eq!(receipt.facts, []);
    }
}
