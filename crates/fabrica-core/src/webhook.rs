//! ADR 0024: the retained portion of a delivery and its disposable runner hint.

use std::num::NonZeroU64;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize, de::Error};
use uuid::Uuid;

use crate::{
    attempt::is_valid_sha40,
    pool::validate_repo_slug,
    telemetry_api::{GitHubTimelineTarget, StoredGitHubTimelineEvent},
};

pub const SSE_EVENT_GITHUB_WAKEUP: &str = "github.wakeup";
pub const PROVISIONAL_TIMELINE_PREFIX: &str = "provisional:";

/// A live hint or a gap in delivery. Neither is evidence of GitHub state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Wakeup {
    Hint(GitHubWakeup),
    Refresh,
}

/// Optional, single-consumer input to a runner wait. Keep the ordinary poll timer
/// running; `None` means the source has stopped. Cancelling a wait is safe.
pub trait WakeupPort: Send + Sync {
    /// Start a live wait without replaying hints buffered during earlier work.
    fn discard_pending(&mut self);
    fn next(&mut self) -> crate::telemetry_api::BoxFuture<'_, Option<Wakeup>>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum WakeupKind {
    Discovery,
    Ci,
}

/// Live-only `github.wakeup` SSE payload. Advisory only, never a command or timeline evidence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct GitHubWakeup {
    #[cfg_attr(feature = "openapi", schema(minimum = 1, maximum = 1))]
    v: u8,
    pub repo: String,
    pub kind: WakeupKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "openapi", schema(value_type = u64, minimum = 1))]
    pub issue: Option<NonZeroU64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "openapi", schema(value_type = u64, minimum = 1))]
    pub pr: Option<NonZeroU64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(
        feature = "openapi",
        schema(nullable = false, pattern = "^[0-9a-f]{40}$")
    )]
    pub head_sha: Option<String>,
}

impl GitHubWakeup {
    pub fn new(
        repo: String,
        kind: WakeupKind,
        issue: Option<NonZeroU64>,
        pr: Option<NonZeroU64>,
        head_sha: Option<String>,
    ) -> Result<Self, &'static str> {
        validate_repo_slug(&repo).map_err(|_| "invalid wakeup repository")?;
        if head_sha.as_deref().is_some_and(|sha| !is_valid_sha40(sha)) {
            return Err("invalid wakeup head SHA");
        }
        Ok(Self {
            v: 1,
            repo,
            kind,
            issue,
            pr,
            head_sha,
        })
    }
}

impl<'de> Deserialize<'de> for GitHubWakeup {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            v: u8,
            repo: String,
            kind: WakeupKind,
            issue: Option<NonZeroU64>,
            pr: Option<NonZeroU64>,
            head_sha: Option<String>,
        }
        let wire = Wire::deserialize(deserializer)?;
        if wire.v != 1 {
            return Err(D::Error::custom("unsupported wakeup version"));
        }
        Self::new(wire.repo, wire.kind, wire.issue, wire.pr, wire.head_sha)
            .map_err(D::Error::custom)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WebhookEvent {
    Issues,
    IssueComment,
    PullRequest,
    PullRequestReview,
    CheckRun,
    CheckSuite,
    WorkflowRun,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WebhookAction {
    Opened,
    Edited,
    Closed,
    Reopened,
    Labeled,
    Unlabeled,
    Assigned,
    Unassigned,
    Created,
    Deleted,
    Synchronize,
    ConvertedToDraft,
    ReadyForReview,
    ReviewRequested,
    ReviewRequestRemoved,
    Enqueued,
    Dequeued,
    AutoMergeEnabled,
    AutoMergeDisabled,
    Submitted,
    Dismissed,
    Completed,
}

/// Receiver-configured App and delivery UUID, not a timeline event identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct WebhookDeliveryKey {
    pub app_id: NonZeroU64,
    pub delivery_id: Uuid,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebhookDelivery {
    pub key: WebhookDeliveryKey,
    pub received_at: DateTime<Utc>,
    pub receipt: WebhookReceipt,
}

impl WebhookDelivery {
    /// Project only transitions without a GitHub ID, on their original thread.
    /// The position within the immutable receipt makes replay idempotent.
    pub fn provisional_timeline_events(&self) -> Vec<StoredGitHubTimelineEvent> {
        let hint = &self.receipt.wakeup;
        let target = match (hint.issue, hint.pr) {
            (Some(issue), None) => GitHubTimelineTarget::Issue(issue.get()),
            (None, Some(pr)) => GitHubTimelineTarget::Pr(pr.get()),
            _ => return Vec::new(),
        };
        self.receipt
            .facts
            .iter()
            .enumerate()
            .filter_map(|(index, fact)| {
                let (event_type, label_name) = match &fact.change {
                    TimelineChange::Labeled { name } => ("labeled", Some(name.clone())),
                    TimelineChange::Unlabeled { name } => ("unlabeled", Some(name.clone())),
                    TimelineChange::Closed => ("closed", None),
                    TimelineChange::Reopened => ("reopened", None),
                    TimelineChange::Merged { .. } | TimelineChange::Reviewed { .. } => return None,
                };
                Some(StoredGitHubTimelineEvent {
                    repo: hint.repo.clone(),
                    entity_type: target.entity_type().into(),
                    entity_number: target.number(),
                    github_event_id: format!(
                        "{PROVISIONAL_TIMELINE_PREFIX}{}:{}:{index}",
                        self.key.app_id, self.key.delivery_id
                    ),
                    event_type: event_type.into(),
                    actor: fact.actor.clone(),
                    label_name,
                    pr_number: hint.pr.map(NonZeroU64::get),
                    merge_commit_sha: None,
                    state_reason: None,
                    occurred_at: fact.occurred_at,
                })
            })
            .collect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebhookInsert {
    Inserted,
    Duplicate,
}

pub const MAX_PENDING_WEBHOOKS: u32 = 500;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingWebhook {
    pub delivery: WebhookDelivery,
    pub attempts: u32,
    pub last_attempt_at: Option<DateTime<Utc>>,
}

/// Body-derived facts only. The receiver supplies App ID, delivery ID and receipt time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebhookReceipt {
    pub installation_id: NonZeroU64,
    pub repository_id: NonZeroU64,
    pub event: WebhookEvent,
    pub action: WebhookAction,
    pub wakeup: GitHubWakeup,
    /// The issue carried the default central Backlog label at delivery time.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub backlog: bool,
    /// Scoped to the issue or PR in `wakeup`, never an inferred linked issue.
    pub facts: Vec<TimelineFact>,
    /// Fetch the original thread for provisional transitions or incomplete evidence.
    pub requires_refresh: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimelineFact {
    pub occurred_at: DateTime<Utc>,
    pub actor: Option<String>,
    pub change: TimelineChange,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TimelineChange {
    Labeled {
        name: String,
    },
    Unlabeled {
        name: String,
    },
    Closed,
    Reopened,
    Merged {
        pr: NonZeroU64,
        merge_commit_sha: Option<String>,
    },
    Reviewed {
        review_id: NonZeroU64,
        state: ReviewState,
    },
}

impl TimelineChange {
    /// `None` requires a delivery-scoped provisional ID, not a time or label key.
    /// Merge snapshots belong on verified linked issues; reviews stay on the PR.
    pub fn stable_id(&self) -> Option<String> {
        match self {
            Self::Merged { pr, .. } => Some(format!("snapshot:pr:{pr}:merged")),
            Self::Reviewed { review_id, .. } => Some(review_id.to_string()),
            Self::Labeled { .. } | Self::Unlabeled { .. } | Self::Closed | Self::Reopened => None,
        }
    }
}

/// A submitted review observation, not a runner approval.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewState {
    Approved,
    ChangesRequested,
    Commented,
}

impl ReviewState {
    pub fn from_github(state: &str) -> Option<Self> {
        match state.to_ascii_lowercase().as_str() {
            "approved" => Some(Self::Approved),
            "changes_requested" => Some(Self::ChangesRequested),
            "commented" => Some(Self::Commented),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Approved => "approved",
            Self::ChangesRequested => "changes_requested",
            Self::Commented => "commented",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn runner_rejects_unknown_versions_and_malformed_hints() {
        for (key, value) in [
            ("v", json!(2)),
            ("kind", json!("approve")),
            ("repo", json!("not-a-repository")),
            ("pr", json!(0)),
            ("head_sha", json!("HEAD")),
            ("action", json!("merge")),
        ] {
            let mut wire = json!({"v":1,"repo":"sample/widget","kind":"ci"});
            wire[key] = value;
            assert!(
                serde_json::from_value::<GitHubWakeup>(wire).is_err(),
                "{key}"
            );
        }
    }
}
