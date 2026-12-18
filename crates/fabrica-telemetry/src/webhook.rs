//! Decode only authenticated GitHub App bodies. No HTTP, persistence or runner decisions.

use std::num::NonZeroU64;

use chrono::{DateTime, Utc};
use fabrica_core::{
    attempt::is_valid_sha40,
    convergence::is_fabrica_check_name,
    pool::validate_repo_slug,
    webhook::{
        GitHubWakeup, ReviewState, TimelineChange, TimelineFact, WakeupKind, WebhookAction,
        WebhookEvent, WebhookReceipt,
    },
};
use serde::{Deserialize, Deserializer, de::IgnoredAny};

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("malformed GitHub webhook")]
pub struct MalformedWebhook;

// Validate object presence without materializing comment text or hook configuration.
struct Object;

impl<'de> Deserialize<'de> for Object {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_map(IgnoredAny).map(|_| Self)
    }
}

#[derive(Deserialize)]
struct Payload {
    hook_id: Option<NonZeroU64>,
    zen: Option<String>,
    hook: Option<Object>,
    action: Option<String>,
    installation: Option<Id>,
    repository: Option<Repository>,
    sender: Option<User>,
    label: Option<Label>,
    number: Option<NonZeroU64>,
    issue: Option<Thread>,
    comment: Option<Object>,
    pull_request: Option<Thread>,
    review: Option<Review>,
    check_run: Option<Completion>,
    check_suite: Option<Completion>,
    workflow_run: Option<Completion>,
}

#[derive(Deserialize)]
struct Id {
    id: NonZeroU64,
}

#[derive(Deserialize)]
struct Repository {
    id: NonZeroU64,
    full_name: String,
}

#[derive(Deserialize)]
struct User {
    login: Option<String>,
}

#[derive(Deserialize)]
struct Label {
    name: Option<String>,
}

#[derive(Deserialize)]
struct Thread {
    number: Option<NonZeroU64>,
    labels: Option<Vec<Label>>,
    pull_request: Option<Object>,
    head: Option<Head>,
    updated_at: Option<String>,
    closed_at: Option<String>,
    merged: Option<bool>,
    merged_at: Option<String>,
    merged_by: Option<User>,
    merge_commit_sha: Option<String>,
}

#[derive(Deserialize)]
struct Head {
    sha: Option<String>,
}

#[derive(Deserialize)]
struct Review {
    id: Option<NonZeroU64>,
    user: Option<User>,
    submitted_at: Option<String>,
    state: Option<String>,
}

#[derive(Deserialize)]
struct Completion {
    name: Option<String>,
    head_sha: Option<String>,
    pull_requests: Option<Vec<AssociatedPr>>,
}

#[derive(Deserialize)]
struct AssociatedPr {
    number: Option<NonZeroU64>,
    base: Option<Base>,
}

#[derive(Deserialize)]
struct Base {
    repo: Option<Id>,
}

impl Completion {
    fn unambiguous_pr(&self, repository_id: NonZeroU64) -> Option<NonZeroU64> {
        let [pr] = self.pull_requests.as_deref()? else {
            return None;
        };
        let base_repo = pr.base.as_ref().and_then(|base| base.repo.as_ref());
        if base_repo.is_some_and(|repo| repo.id != repository_id) {
            return None;
        }
        pr.number
    }
}

impl Payload {
    // The event header is not covered by the body MAC. In particular, an edited
    // comment also contains an issue and an edited review also contains a PR.
    fn event(&self, header: &str) -> Result<Option<WebhookEvent>, MalformedWebhook> {
        use WebhookEvent::{
            CheckRun, CheckSuite, IssueComment, Issues, PullRequest, PullRequestReview, WorkflowRun,
        };
        let event = match header {
            "ping" => None,
            "issues" => Some(Issues),
            "issue_comment" => Some(IssueComment),
            "pull_request" => Some(PullRequest),
            "pull_request_review" => Some(PullRequestReview),
            "check_run" => Some(CheckRun),
            "check_suite" => Some(CheckSuite),
            "workflow_run" => Some(WorkflowRun),
            _ => return Err(MalformedWebhook),
        };
        if self.issue.is_some() != matches!(event, Some(Issues | IssueComment))
            || self.comment.is_some() != (event == Some(IssueComment))
            || self.pull_request.is_some() != matches!(event, Some(PullRequest | PullRequestReview))
            || self.review.is_some() != (event == Some(PullRequestReview))
            || self.check_run.is_some() != (event == Some(CheckRun))
            || self.check_suite.is_some() != (event == Some(CheckSuite))
            || self.workflow_run.is_some() != (event == Some(WorkflowRun))
            || self.hook_id.is_some() != event.is_none()
            || self.action.is_some() != event.is_some()
            || (event.is_none() && self.zen.is_none() && self.hook.is_none())
        {
            return Err(MalformedWebhook);
        }
        Ok(event)
    }
}

fn supported_action(event: WebhookEvent, action: &str) -> Option<WebhookAction> {
    use WebhookAction as A;
    use WebhookEvent::{
        CheckRun, CheckSuite, IssueComment, Issues, PullRequest, PullRequestReview, WorkflowRun,
    };
    Some(match (event, action) {
        (Issues | PullRequest, "opened") => A::Opened,
        (Issues | PullRequest | IssueComment | PullRequestReview, "edited") => A::Edited,
        (Issues | PullRequest, "closed") => A::Closed,
        (Issues | PullRequest, "reopened") => A::Reopened,
        (Issues | PullRequest, "labeled") => A::Labeled,
        (Issues | PullRequest, "unlabeled") => A::Unlabeled,
        (Issues | PullRequest, "assigned") => A::Assigned,
        (Issues | PullRequest, "unassigned") => A::Unassigned,
        (Issues | IssueComment, "deleted") => A::Deleted,
        (IssueComment, "created") => A::Created,
        (PullRequest, "synchronize") => A::Synchronize,
        (PullRequest, "converted_to_draft") => A::ConvertedToDraft,
        (PullRequest, "ready_for_review") => A::ReadyForReview,
        (PullRequest, "review_requested") => A::ReviewRequested,
        (PullRequest, "review_request_removed") => A::ReviewRequestRemoved,
        (PullRequest, "enqueued") => A::Enqueued,
        (PullRequest, "dequeued") => A::Dequeued,
        (PullRequest, "auto_merge_enabled") => A::AutoMergeEnabled,
        (PullRequest, "auto_merge_disabled") => A::AutoMergeDisabled,
        (PullRequestReview, "submitted") => A::Submitted,
        (PullRequestReview, "dismissed") => A::Dismissed,
        (CheckRun | CheckSuite | WorkflowRun, "completed") => A::Completed,
        _ => return None,
    })
}

/// Call only after signature verification. `Ok(None)` is a ping or ignored action.
/// The receiver must check the returned installation, repository ID and name
/// against its configured allowlist before accepting work.
pub fn normalize_webhook(
    header: &str,
    body: &[u8],
) -> Result<Option<WebhookReceipt>, MalformedWebhook> {
    let Some(delivery) = decode_webhook(header, body)? else {
        return Ok(None);
    };
    normalize_delivery(delivery)
}

/// Keep the signed source available for authorization even for ignored actions
/// and repository-scoped pings. Only a repository-free ping has no source.
pub(crate) struct RepositoryWebhook {
    pub installation_id: NonZeroU64,
    pub repository_id: NonZeroU64,
    pub repo: String,
    event: Option<WebhookEvent>,
    payload: Payload,
}

pub(crate) fn decode_webhook(
    header: &str,
    body: &[u8],
) -> Result<Option<RepositoryWebhook>, MalformedWebhook> {
    let mut payload: Payload = serde_json::from_slice(body).map_err(|_| MalformedWebhook)?;
    let event = payload.event(header)?;
    if event.is_none() && payload.repository.is_none() {
        return Ok(None);
    }
    let installation_id = payload.installation.take().ok_or(MalformedWebhook)?.id;
    let repository = payload.repository.take().ok_or(MalformedWebhook)?;
    validate_repo_slug(&repository.full_name).map_err(|_| MalformedWebhook)?;
    Ok(Some(RepositoryWebhook {
        installation_id,
        repository_id: repository.id,
        repo: repository.full_name,
        event,
        payload,
    }))
}

pub(crate) fn normalize_delivery(
    delivery: RepositoryWebhook,
) -> Result<Option<WebhookReceipt>, MalformedWebhook> {
    let Some(event) = delivery.event else {
        return Ok(None);
    };
    let payload = delivery.payload;
    let action = payload
        .action
        .filter(|a| !a.trim().is_empty())
        .ok_or(MalformedWebhook)?;
    let Some(action) = supported_action(event, &action) else {
        return Ok(None);
    };

    let mut facts = Vec::new();
    let mut requires_refresh = false;
    let mut backlog = false;
    let repo = delivery.repo;
    let wakeup = if let Some(ci) = payload
        .check_run
        .or(payload.check_suite)
        .or(payload.workflow_run)
    {
        if event == WebhookEvent::CheckRun {
            let name = ci
                .name
                .as_deref()
                .filter(|n| !n.trim().is_empty())
                .ok_or(MalformedWebhook)?;
            if is_fabrica_check_name(name) {
                return Ok(None);
            }
        }
        let pr = ci.unambiguous_pr(delivery.repository_id);
        GitHubWakeup::new(repo, WakeupKind::Ci, None, pr, ci.head_sha)
    } else {
        let (thread, is_pr, number, head_sha) = if let Some(issue) = payload.issue {
            let is_pr = issue.pull_request.is_some();
            if is_pr && event != WebhookEvent::IssueComment {
                return Err(MalformedWebhook);
            }
            backlog = !is_pr
                && issue.labels.iter().flatten().any(|label| {
                    label.name.as_deref().is_some_and(|name| {
                        name.trim()
                            .eq_ignore_ascii_case(fabrica_core::init::BACKLOG_ISSUE_LABEL)
                    })
                });
            let number = issue.number.ok_or(MalformedWebhook)?;
            (issue, is_pr, number, None)
        } else {
            let mut pr = payload.pull_request.ok_or(MalformedWebhook)?;
            if pr.number.zip(payload.number).is_some_and(|(a, b)| a != b) {
                return Err(MalformedWebhook);
            }
            let number = pr.number.or(payload.number).ok_or(MalformedWebhook)?;
            let head_sha = pr.head.take().and_then(|head| head.sha);
            (pr, true, number, head_sha)
        };
        if let Some(review) = payload.review {
            if action == WebhookAction::Submitted {
                let fact = review_fact(review);
                requires_refresh = fact.as_ref().is_none_or(|f| f.actor.is_none());
                facts.extend(fact);
            }
        } else if matches!(
            action,
            WebhookAction::Labeled
                | WebhookAction::Unlabeled
                | WebhookAction::Closed
                | WebhookAction::Reopened
        ) {
            requires_refresh = true;
            facts.extend(transition(&thread, action, payload.label, payload.sender));
            if is_pr
                && action == WebhookAction::Closed
                && thread.merged == Some(true)
                && let Some(occurred_at) = timestamp(thread.merged_at.as_deref())
            {
                facts.push(TimelineFact {
                    occurred_at,
                    actor: login(thread.merged_by),
                    change: TimelineChange::Merged {
                        pr: number,
                        merge_commit_sha: thread.merge_commit_sha.filter(|sha| is_valid_sha40(sha)),
                    },
                });
            }
        }
        GitHubWakeup::new(
            repo,
            WakeupKind::Discovery,
            (!is_pr).then_some(number),
            is_pr.then_some(number),
            head_sha,
        )
    }
    .map_err(|_| MalformedWebhook)?;
    Ok(Some(WebhookReceipt {
        installation_id: delivery.installation_id,
        repository_id: delivery.repository_id,
        event,
        action,
        wakeup,
        backlog,
        facts,
        requires_refresh,
    }))
}

fn timestamp(value: Option<&str>) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value?)
        .ok()
        .map(|time| time.to_utc())
}

fn login(user: Option<User>) -> Option<String> {
    user?.login.filter(|name| !name.trim().is_empty())
}

fn transition(
    thread: &Thread,
    action: WebhookAction,
    label: Option<Label>,
    sender: Option<User>,
) -> Option<TimelineFact> {
    let (time, change) = match action {
        WebhookAction::Closed => (&thread.closed_at, TimelineChange::Closed),
        WebhookAction::Reopened => (&thread.updated_at, TimelineChange::Reopened),
        WebhookAction::Labeled | WebhookAction::Unlabeled => {
            let name = label?.name.filter(|name| !name.trim().is_empty())?;
            let change = if action == WebhookAction::Labeled {
                TimelineChange::Labeled { name }
            } else {
                TimelineChange::Unlabeled { name }
            };
            (&thread.updated_at, change)
        }
        _ => return None,
    };
    Some(TimelineFact {
        occurred_at: timestamp(time.as_deref())?,
        actor: login(sender),
        change,
    })
}

fn review_fact(review: Review) -> Option<TimelineFact> {
    let state = ReviewState::from_github(&review.state?)?;
    Some(TimelineFact {
        occurred_at: timestamp(review.submitted_at.as_deref())?,
        actor: login(review.user),
        change: TimelineChange::Reviewed {
            review_id: review.id?,
            state,
        },
    })
}

#[cfg(test)]
mod tests;
