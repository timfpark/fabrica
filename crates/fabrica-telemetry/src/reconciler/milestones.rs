use chrono::{DateTime, Utc};
use fabrica_core::config::LogLevel;
use fabrica_core::telemetry::{CorrelationContext, LogRecord, events};
use fabrica_core::telemetry_api::{
    GitHubIssueSnapshot, IssueLifecycleSummary, StoredGitHubTimelineEvent,
};
use serde_json::{Map, json};

pub(super) fn issue_snapshot_events(
    repo: &str,
    issue_number: u64,
    snapshot: &GitHubIssueSnapshot,
) -> Vec<StoredGitHubTimelineEvent> {
    let event = |kind: &str, occurred_at, state_reason| StoredGitHubTimelineEvent {
        repo: repo.into(),
        entity_type: "issue".into(),
        entity_number: issue_number,
        github_event_id: format!("snapshot:issue:{issue_number}:{kind}"),
        event_type: kind.into(),
        actor: None,
        label_name: None,
        pr_number: None,
        merge_commit_sha: None,
        state_reason,
        occurred_at,
    };
    let mut events = vec![event("created", snapshot.created_at, None)];
    if let Some(closed_at) = snapshot.closed_at {
        events.push(event("closed", closed_at, snapshot.state_reason.clone()));
    }
    events
}

pub(super) fn merge_snapshot(
    repo: &str,
    pr: u64,
    occurred_at: DateTime<Utc>,
    actor: Option<String>,
    merge_commit_sha: Option<String>,
) -> StoredGitHubTimelineEvent {
    StoredGitHubTimelineEvent {
        repo: repo.into(),
        entity_type: "pr".into(),
        entity_number: pr,
        github_event_id: format!("snapshot:pr:{pr}:merged"),
        event_type: "merged".into(),
        actor,
        label_name: None,
        pr_number: Some(pr),
        merge_commit_sha,
        state_reason: None,
        occurred_at,
    }
}

pub(crate) fn update_reconciled_fields(
    record: &mut LogRecord,
    lifecycle: &IssueLifecycleSummary,
    github_events: &[StoredGitHubTimelineEvent],
) {
    let fields = &mut record.fields;
    match record.event.as_str() {
        events::PR_MERGED_RECONCILED => {
            if let Some(at) = lifecycle.handoff_at {
                fields.insert("handoff_at".into(), json!(at.to_rfc3339()));
            }
        }
        events::ISSUE_COMPLETED_RECONCILED => {
            if let Some(reason) = github_events.iter().find_map(|e| {
                (e.entity_type == "issue" && e.event_type == "closed" && e.occurred_at == record.ts)
                    .then_some(e.state_reason.as_ref())
                    .flatten()
            }) {
                fields.insert("state_reason".into(), json!(reason));
            }
        }
        _ => return,
    }
    if let Some(by) = &lifecycle.merged_by {
        fields.insert("merged_by".into(), json!(by));
    }
    if let Some(lt) = lifecycle.lead_time_ms {
        fields.insert("lead_time_ms".into(), json!(lt));
    }
    if let Some(ct) = lifecycle.cycle_time_ms {
        fields.insert("cycle_time_ms".into(), json!(ct));
    }
    fields.insert("human_wait_ms".into(), json!(lifecycle.human_wait_ms));
}

pub(super) fn build_human_merge_reconciled_events(
    reconciler_agent: &str,
    lifecycle: &IssueLifecycleSummary,
    runner_events: &[LogRecord],
    github_events: &[StoredGitHubTimelineEvent],
) -> Vec<LogRecord> {
    let (Some(handoff), Some(merged_at), Some(pr_num)) = (
        lifecycle.handoff_at,
        lifecycle.merged_at,
        lifecycle.pr_number,
    ) else {
        return Vec::new();
    };
    if merged_at < handoff {
        return Vec::new();
    }
    let merge_commit_sha = github_events
        .iter()
        .find(|event| {
            event.entity_type == "issue"
                && event.pr_number == Some(pr_num)
                && event.event_type == "merged"
                && event.occurred_at == merged_at
        })
        .and_then(|event| event.merge_commit_sha.clone());

    let mut out = Vec::new();
    let has_pr_merged = runner_events.iter().any(|e| {
        (e.pr_number.is_none() || e.pr_number == Some(pr_num))
            && matches!(
                e.event.as_str(),
                events::PR_MERGED | events::PR_MERGED_RECONCILED
            )
    });

    let corr = CorrelationContext {
        agent: reconciler_agent.to_string(),
        repo: lifecycle.repo.clone(),
        run_id: "reconciler".to_string(),
        workflow: Some(lifecycle.workflow.clone()),
        stage: None,
        issue_number: Some(lifecycle.issue_number),
        issue_trace_id: Some(lifecycle.issue_trace_id.clone()),
        pr_number: lifecycle.pr_number,
        base_sha: None,
        head_sha: None,
        merge_commit_sha,
        copilot_session_id: None,
    };
    if !has_pr_merged {
        let mut fields = Map::new();
        fields.insert("reconciled".to_string(), json!(true));
        fields.insert("merged_at".to_string(), json!(merged_at.to_rfc3339()));

        let mut record = LogRecord::new(
            LogLevel::Info,
            events::PR_MERGED_RECONCILED,
            &corr,
            merged_at,
            fields,
        );
        record.event_id = format!(
            "reconciled:{}:issue:{}:pr:{}:merged",
            lifecycle.repo, lifecycle.issue_number, pr_num
        );
        out.push(record);
    }

    if let Some(closed_at) = lifecycle.closed_at
        && github_events.iter().any(|e| {
            e.entity_type == "issue" && e.event_type == "closed" && e.occurred_at == closed_at
        })
    {
        let has_issue_completed = runner_events.iter().any(|e| {
            matches!(
                e.event.as_str(),
                events::ISSUE_COMPLETED | events::ISSUE_COMPLETED_RECONCILED
            )
        });
        if !has_issue_completed {
            let mut fields = Map::new();
            fields.insert("reconciled".to_string(), json!(true));
            fields.insert("closed_at".to_string(), json!(closed_at.to_rfc3339()));

            let mut record = LogRecord::new(
                LogLevel::Info,
                events::ISSUE_COMPLETED_RECONCILED,
                &corr,
                closed_at,
                fields,
            );
            record.event_id = format!(
                "reconciled:{}:issue:{}:completed",
                lifecycle.repo, lifecycle.issue_number
            );
            out.push(record);
        }
    }

    for record in &mut out {
        update_reconciled_fields(record, lifecycle, github_events);
    }
    out
}
