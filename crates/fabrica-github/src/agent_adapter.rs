use crate::backlog::{BacklogCoordinator, BacklogMutationOutcome};
use crate::backlog_lock::{LockRuntime, SystemLockRuntime};
use crate::gh::{GhClient, GhError, GhExecutor, GhIssue, GhPullRequest, IssueCreation};
use crate::prerequisites::PrerequisiteResolver;
use crate::routing::resolve_issue_human_owner;
use chrono::{DateTime, Utc};
use fabrica_core::agent::{
    AgentIssue, AgentIssueComment, AgentPortError, AgentPullRequest, BacklogMutationStatus,
    BacklogOwners, BacklogPort, BacklogScanResult, BacklogScanSnapshot, BacklogTarget, ClaimCheck,
    ClosedBacklogItem, CreatedIssue, CreatedPullRequest, DraftTransitionOutcome,
    EligibleBacklogItem, GitHubAgentPort, IssueAssignmentEvent, IssueLinkMutation,
    LabelApplication, LabeledBacklogItem, MergePullRequestResult, NeedsHumanEvent,
    ReviewRequestOutcome, ReviewWaitHistory, Tier1Backlog, TriageObservation,
    WorkflowPushCapability,
};
use fabrica_core::attempt::{NeedsHumanUnlabelEvent, PrConversationComment};
use fabrica_core::backlog::{
    BacklogDocument, BacklogMutation, BacklogSchemaError, ClaimConwipLimit, DependencySource,
    PrerequisiteStateEvaluation, WorkGraphCapabilities, evaluate_live_prerequisite_state,
    parse_backlog_document,
};
use fabrica_core::check_run::{CheckRunError, CheckRunRequest, CheckRunResult};
use fabrica_core::config::{FabricaConfig, LogLevel, MergeStrategy};
use fabrica_core::convergence::{
    AgentPullRequestDetail, CheckRunInfo, CiReadMode, PrReview, PrReviewThread,
    ReviewCommentSource, ReviewDismissalOutcome, ReviewDismissalRequest, ReviewSubmissionOutcome,
    ReviewSubmissionRequest,
};
use fabrica_core::copilot::BoxFuture;
use fabrica_core::delivery::{
    DeliveryBranch, DeliveryCheck, DeliveryCursor, DeliveryIssue, DeliveryPage, DeliveryPr,
    DeliveryRun, DeliveryScan, NativeFields,
};
use fabrica_core::marker::{ActorUserType, TrustedActorPolicy};
use fabrica_core::routing::HumanOwnerResolution;
use fabrica_core::telemetry::{
    CorrelationContext, LogRecord, MetricsSinkPort, TelemetrySink, events,
};
use serde_json::{Map, json};
use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU64;
use std::sync::Arc;

pub(crate) fn map_issue(raw: GhIssue) -> AgentIssue {
    let author = raw.author();
    AgentIssue {
        number: raw.number,
        database_id: raw.id,
        issue_type: raw.issue_type.map(|t| t.name),
        title: raw.title,
        body: raw.body.unwrap_or_default(),
        state: raw.state,
        state_reason: raw.state_reason,
        created_at: raw.created_at,
        author,
        author_user_type: raw
            .user
            .as_ref()
            .and_then(|u| u.user_type.as_deref())
            .map(ActorUserType::from_github_str),
        labels: raw.labels.into_iter().map(|l| l.name).collect(),
        assignees: raw.assignees.into_iter().map(|a| a.login).collect(),
        is_pull_request: raw.pull_request.is_some(),
    }
}

pub(crate) fn map_pr(raw: GhPullRequest) -> AgentPullRequest {
    let is_fork = match (&raw.head.repo, &raw.base.repo) {
        (Some(head_repo), Some(base_repo)) => !head_repo
            .full_name
            .eq_ignore_ascii_case(&base_repo.full_name),
        // GitHub returns `head.repo: null` when a contributor deleted their fork repository.
        (None, Some(_)) => true,
        _ => false,
    };
    let (author, author_user_type) = match raw.user {
        Some(u) => (
            Some(u.login),
            u.user_type.as_deref().map(ActorUserType::from_github_str),
        ),
        None => (None, None),
    };
    AgentPullRequest {
        number: raw.number,
        closing_issues: raw.closing_issues,
        node_id: raw.node_id,
        is_draft: raw.draft,
        title: raw.title,
        body: raw.body.unwrap_or_default(),
        state: raw.state,
        head_ref: raw.head.ref_name,
        head_sha: raw.head.sha,
        base_ref: raw.base.ref_name,
        author,
        author_user_type,
        is_fork,
        labels: raw.labels.into_iter().map(|l| l.name).collect(),
        assignees: raw.assignees.into_iter().map(|a| a.login).collect(),
    }
}

fn map_pr_for_repo(raw: GhPullRequest, repo: &str) -> AgentPullRequest {
    let same_repo = [&raw.head, &raw.base].iter().all(|reference| {
        reference
            .repo
            .as_ref()
            .is_some_and(|r| r.full_name.eq_ignore_ascii_case(repo))
    });
    let mut pr = map_pr(raw);
    pr.is_fork = !same_repo;
    pr
}

fn map_pr_detail(raw: GhPullRequest, repo: &str) -> AgentPullRequestDetail {
    let mergeable = raw.mergeable;
    let mergeable_state = raw.mergeable_state.clone();
    let review_decision = raw.review_decision.clone();
    let head_pusher = raw.head_pusher.clone();
    let created_at = raw.created_at;
    AgentPullRequestDetail {
        base_sha: raw.base.sha.clone(),
        pr: map_pr_for_repo(raw, repo),
        mergeable,
        mergeable_state,
        review_decision,
        head_pusher,
        created_at,
    }
}

fn map_mutation_outcome(outcome: BacklogMutationOutcome) -> BacklogMutationStatus {
    match outcome {
        BacklogMutationOutcome::Updated {
            verify_retries,
            no_op,
        } => BacklogMutationStatus::Updated {
            verify_retries,
            no_op,
        },
        BacklogMutationOutcome::AbortedSchemaError(err) => {
            BacklogMutationStatus::AbortedSchemaError(err)
        }
        BacklogMutationOutcome::AbortedMalformedTargetRow {
            issue_number,
            reason,
        } => BacklogMutationStatus::AbortedMalformedTargetRow {
            issue_number,
            reason,
        },
        BacklogMutationOutcome::AbortedRowNotFound { issue_number } => {
            BacklogMutationStatus::AbortedRowNotFound { issue_number }
        }
        BacklogMutationOutcome::AbortedAlreadyClaimed {
            current_owner,
            claim_rolled_back,
        } => BacklogMutationStatus::AbortedAlreadyClaimed {
            current_owner,
            claim_rolled_back,
        },
        BacklogMutationOutcome::AbortedIneligible {
            reason,
            claim_rolled_back,
        } => BacklogMutationStatus::AbortedIneligible {
            reason,
            claim_rolled_back,
        },
        BacklogMutationOutcome::AbortedConwipCapReached {
            active,
            max,
            claim_rolled_back,
        } => BacklogMutationStatus::AbortedConwipCapReached {
            active,
            max,
            claim_rolled_back,
        },
        BacklogMutationOutcome::AbortedNotOwned {
            issue_number,
            current_owner,
        } => BacklogMutationStatus::AbortedNotOwned {
            issue_number,
            current_owner,
        },
        BacklogMutationOutcome::ConflictAbortedHumanSuperseded {
            details,
            claim_rolled_back,
        } => BacklogMutationStatus::ConflictAbortedHumanSuperseded {
            details,
            claim_rolled_back,
        },
        BacklogMutationOutcome::AcquireExhaustedClaimRolledBack => {
            BacklogMutationStatus::AcquireExhaustedClaimRolledBack
        }
        BacklogMutationOutcome::AcquireExhaustedProceeded => {
            BacklogMutationStatus::AcquireExhaustedProceeded
        }
        BacklogMutationOutcome::AcquireExhaustedNotedOnIssue => {
            BacklogMutationStatus::AcquireExhaustedNotedOnIssue
        }
        BacklogMutationOutcome::VerificationFailedClaimRolledBack { retries_attempted } => {
            BacklogMutationStatus::VerificationFailedClaimRolledBack { retries_attempted }
        }
        BacklogMutationOutcome::VerificationFailedProceeded { retries_attempted } => {
            BacklogMutationStatus::VerificationFailedProceeded { retries_attempted }
        }
        BacklogMutationOutcome::VerificationFailedNotedOnIssue { retries_attempted } => {
            BacklogMutationStatus::VerificationFailedNotedOnIssue { retries_attempted }
        }
    }
}

/// Concrete [`GitHubAgentPort`] adapter backed by [`GhClient`].
pub struct GitHubAgentAdapter<E: GhExecutor> {
    gh: Arc<GhClient<E>>,
}

impl<E: GhExecutor> GitHubAgentAdapter<E> {
    pub fn new(gh: Arc<GhClient<E>>) -> Self {
        Self { gh }
    }
}

impl<E: GhExecutor + 'static> GitHubAgentPort for GitHubAgentAdapter<E> {
    fn delivery_retry_after(&self) -> std::time::Duration {
        self.gh.delivery_retry_after()
    }

    fn record_delivery_comment<'a>(
        &'a self,
        repo: &'a str,
        number: u64,
        body: &'a str,
    ) -> BoxFuture<'a, Result<Option<NonZeroU64>, AgentPortError>> {
        Box::pin(async move {
            self.gh
                .record_delivery_comment(repo, number, body)
                .await
                .map_err(|e| AgentPortError::GitHub(e.to_string()))
        })
    }

    fn withdraw_delivery<'a>(
        &'a self,
        node_id: &'a str,
        action: fabrica_core::delivery::Withdrawal,
    ) -> BoxFuture<'a, Result<(), AgentPortError>> {
        Box::pin(async move {
            self.gh
                .withdraw_delivery(node_id, action)
                .await
                .map_err(|e| AgentPortError::GitHub(e.to_string()))
        })
    }

    fn delivery_page<'a>(
        &'a self,
        repo: &'a str,
        author: &'a str,
        scan: DeliveryScan,
        cursor: Option<&'a DeliveryCursor>,
    ) -> BoxFuture<'a, Result<DeliveryPage, AgentPortError>> {
        Box::pin(async move {
            self.gh
                .delivery_page(repo, author, scan, cursor)
                .await
                .map_err(|e| AgentPortError::GitHub(e.to_string()))
        })
    }

    fn delivery_pr<'a>(
        &'a self,
        repo: &'a str,
        number: u64,
        fields: NativeFields,
    ) -> BoxFuture<'a, Result<DeliveryPr, AgentPortError>> {
        Box::pin(async move {
            self.gh
                .delivery_pr(repo, number, fields)
                .await
                .map_err(|e| AgentPortError::GitHub(e.to_string()))
        })
    }

    fn delivery_branch<'a>(
        &'a self,
        repo: &'a str,
        branch: &'a str,
        commit: &'a str,
    ) -> BoxFuture<'a, Result<DeliveryBranch, AgentPortError>> {
        Box::pin(async move {
            self.gh
                .delivery_branch(repo, branch, commit)
                .await
                .map_err(|e| AgentPortError::GitHub(e.to_string()))
        })
    }

    fn delivery_checks<'a>(
        &'a self,
        repo: &'a str,
        sha: &'a str,
        include_statuses: bool,
    ) -> BoxFuture<'a, Result<Vec<DeliveryCheck>, AgentPortError>> {
        Box::pin(async move {
            self.gh
                .delivery_checks(repo, sha, include_statuses)
                .await
                .map_err(|e| AgentPortError::GitHub(e.to_string()))
        })
    }

    fn delivery_run<'a>(
        &'a self,
        repo: &'a str,
        sha: &'a str,
        run_id: u64,
    ) -> BoxFuture<'a, Result<DeliveryRun, AgentPortError>> {
        Box::pin(async move {
            self.gh
                .delivery_run(repo, sha, run_id)
                .await
                .map_err(|e| AgentPortError::GitHub(e.to_string()))
        })
    }

    fn delivery_job_log<'a>(
        &'a self,
        repo: &'a str,
        job_id: u64,
    ) -> BoxFuture<'a, Result<String, AgentPortError>> {
        Box::pin(async move {
            self.gh
                .delivery_job_log(repo, job_id)
                .await
                .map_err(|e| AgentPortError::GitHub(e.to_string()))
        })
    }

    fn delivery_is_ancestor<'a>(
        &'a self,
        repo: &'a str,
        ancestor: &'a str,
        descendant: &'a str,
    ) -> BoxFuture<'a, Result<bool, AgentPortError>> {
        Box::pin(async move {
            self.gh
                .delivery_is_ancestor(repo, ancestor, descendant)
                .await
                .map_err(|e| AgentPortError::GitHub(e.to_string()))
        })
    }

    fn delivery_issue<'a>(
        &'a self,
        repo: &'a str,
        number: u64,
    ) -> BoxFuture<'a, Result<DeliveryIssue, AgentPortError>> {
        Box::pin(async move {
            self.gh
                .delivery_issue(repo, number)
                .await
                .map_err(|e| AgentPortError::GitHub(e.to_string()))
        })
    }

    fn delivery_evidence<'a>(
        &'a self,
        repo: &'a str,
        branch: &'a str,
        config: &'a FabricaConfig,
    ) -> BoxFuture<'a, Result<fabrica_core::delivery::DeliveryEvidence, AgentPortError>> {
        Box::pin(async move {
            let rules = self
                .gh
                .get_branch_rules(repo, branch)
                .await
                .map_err(|e| AgentPortError::GitHub(e.to_string()))?;
            self.gh
                .delivery_evidence(repo, branch, &config.merge, rules)
                .await
                .map_err(|e| AgentPortError::GitHub(e.to_string()))
        })
    }

    fn get_parent_chain<'a>(
        &'a self,
        repo: &'a str,
        issue_number: u64,
    ) -> BoxFuture<'a, Result<Vec<u64>, AgentPortError>> {
        Box::pin(async move {
            self.gh
                .get_parent_chain(repo, issue_number)
                .await
                .map_err(|e| AgentPortError::GitHub(e.to_string()))
        })
    }

    fn latest_label_application<'a>(
        &'a self,
        repo: &'a str,
        issue_number: u64,
        label: &'a str,
    ) -> BoxFuture<'a, Result<Option<LabelApplication>, AgentPortError>> {
        Box::pin(async move {
            self.gh
                .latest_label_application(repo, issue_number, label)
                .await
                .map_err(|e| AgentPortError::GitHub(e.to_string()))
        })
    }

    fn list_assigned_open_issues<'a>(
        &'a self,
        repo: &'a str,
        assignee: &'a str,
    ) -> BoxFuture<'a, Result<Vec<AgentIssue>, AgentPortError>> {
        Box::pin(async move {
            let (issues, _) = self
                .gh
                .list_assigned_open_issues(repo, assignee)
                .await
                .map_err(|e| AgentPortError::GitHub(e.to_string()))?;
            Ok(issues.into_iter().map(map_issue).collect())
        })
    }

    fn list_open_prs<'a>(
        &'a self,
        repo: &'a str,
    ) -> BoxFuture<'a, Result<Vec<AgentPullRequest>, AgentPortError>> {
        Box::pin(async move {
            let (prs, _) = self
                .gh
                .list_open_pull_requests(repo)
                .await
                .map_err(|e| AgentPortError::GitHub(e.to_string()))?;
            Ok(prs.into_iter().map(map_pr).collect())
        })
    }

    fn followup_open_work<'a>(
        &'a self,
        repo: &'a str,
    ) -> BoxFuture<'a, Result<Vec<AgentIssue>, AgentPortError>> {
        Box::pin(async move {
            self.gh
                .followup_open_work(repo)
                .await
                .map(|items| items.into_iter().map(map_issue).collect())
                .map_err(|e| AgentPortError::GitHub(e.to_string()))
        })
    }

    fn get_issue_uncached<'a>(
        &'a self,
        repo: &'a str,
        issue_number: u64,
    ) -> BoxFuture<'a, Result<AgentIssue, AgentPortError>> {
        Box::pin(async move {
            let (issue, _) = self
                .gh
                .get_issue_uncached(repo, issue_number)
                .await
                .map_err(|e| AgentPortError::GitHub(e.to_string()))?;
            Ok(map_issue(issue))
        })
    }

    fn get_issue_comments<'a>(
        &'a self,
        repo: &'a str,
        issue_number: u64,
    ) -> BoxFuture<'a, Result<Vec<AgentIssueComment>, AgentPortError>> {
        Box::pin(async move {
            let raw = self
                .gh
                .get_issue_comments(repo, issue_number)
                .await
                .map_err(|e| AgentPortError::GitHub(e.to_string()))?;
            Ok(raw
                .into_iter()
                .map(|c| AgentIssueComment {
                    id: c.id.to_string(),
                    author_user_type: c
                        .user
                        .as_ref()
                        .and_then(|u| u.user_type.as_deref())
                        .map(ActorUserType::from_github_str),
                    author: c.user.map_or_else(|| "unknown".to_string(), |u| u.login),
                    body: c.body.unwrap_or_default(),
                    created_at: c.created_at,
                })
                .collect())
        })
    }

    fn get_issue_assignment_timeline<'a>(
        &'a self,
        repo: &'a str,
        issue_number: u64,
    ) -> BoxFuture<'a, Result<Vec<IssueAssignmentEvent>, AgentPortError>> {
        Box::pin(async move {
            self.gh
                .get_issue_assignment_events(repo, issue_number)
                .await
                .map_err(|e| AgentPortError::GitHub(e.to_string()))
        })
    }

    fn get_issue_triage_timestamp<'a>(
        &'a self,
        repo: &'a str,
        issue_number: u64,
    ) -> BoxFuture<'a, Result<Option<DateTime<Utc>>, AgentPortError>> {
        Box::pin(async move {
            self.gh
                .issue_triage_timestamp(repo, issue_number)
                .await
                .map_err(|e| AgentPortError::GitHub(e.to_string()))
        })
    }

    fn deferral_triage<'a>(
        &'a self,
        repo: &'a str,
        issue_number: u64,
    ) -> BoxFuture<'a, Result<Option<TriageObservation>, AgentPortError>> {
        Box::pin(async move {
            self.gh
                .deferral_triage(repo, issue_number)
                .await
                .map_err(|e| match e {
                    GhError::DeferralBackoff(delay) => AgentPortError::GitHubBackoff(delay),
                    other => AgentPortError::GitHub(other.to_string()),
                })
        })
    }

    fn add_issue_assignees<'a>(
        &'a self,
        repo: &'a str,
        issue_number: u64,
        assignees: &'a [String],
    ) -> BoxFuture<'a, Result<(), AgentPortError>> {
        Box::pin(async move {
            self.gh
                .add_assignees(repo, issue_number, assignees)
                .await
                .map_err(|e| AgentPortError::GitHub(e.to_string()))?;
            Ok(())
        })
    }

    fn remove_issue_assignees<'a>(
        &'a self,
        repo: &'a str,
        issue_number: u64,
        assignees: &'a [String],
    ) -> BoxFuture<'a, Result<(), AgentPortError>> {
        Box::pin(async move {
            self.gh
                .remove_assignees(repo, issue_number, assignees)
                .await
                .map_err(|e| AgentPortError::GitHub(e.to_string()))?;
            Ok(())
        })
    }

    fn add_issue_labels<'a>(
        &'a self,
        repo: &'a str,
        issue_number: u64,
        labels: &'a [String],
    ) -> BoxFuture<'a, Result<(), AgentPortError>> {
        Box::pin(async move {
            self.gh
                .add_labels(repo, issue_number, labels)
                .await
                .map_err(|e| AgentPortError::GitHub(e.to_string()))?;
            Ok(())
        })
    }

    fn remove_issue_label<'a>(
        &'a self,
        repo: &'a str,
        issue_number: u64,
        label: &'a str,
    ) -> BoxFuture<'a, Result<(), AgentPortError>> {
        Box::pin(async move {
            self.gh
                .remove_label_optional(repo, issue_number, label)
                .await
                .map_err(|e| AgentPortError::GitHub(e.to_string()))
        })
    }

    fn comment_issue<'a>(
        &'a self,
        repo: &'a str,
        issue_number: u64,
        body: &'a str,
    ) -> BoxFuture<'a, Result<(), AgentPortError>> {
        Box::pin(async move {
            self.comment_issue_with_id(repo, issue_number, body).await?;
            Ok(())
        })
    }

    fn comment_issue_once<'a>(
        &'a self,
        repo: &'a str,
        issue_number: u64,
        body: &'a str,
    ) -> BoxFuture<'a, Result<(), AgentPortError>> {
        Box::pin(async move {
            self.gh
                .comment_issue_once(repo, issue_number, body)
                .await
                .map_err(|e| AgentPortError::GitHub(e.to_string()))
        })
    }

    fn comment_issue_with_id<'a>(
        &'a self,
        repo: &'a str,
        issue_number: u64,
        body: &'a str,
    ) -> BoxFuture<'a, Result<Option<NonZeroU64>, AgentPortError>> {
        #[derive(serde::Deserialize)]
        struct CreatedComment {
            id: NonZeroU64,
        }
        Box::pin(async move {
            let response = self
                .gh
                .comment_issue(repo, issue_number, body)
                .await
                .map_err(|e| AgentPortError::GitHub(e.to_string()))?;
            // The POST succeeded even if the response lacks usable metadata.
            Ok(serde_json::from_str::<CreatedComment>(&response.body)
                .ok()
                .map(|c| c.id))
        })
    }

    fn open_prs_for_head_uncached<'a>(
        &'a self,
        repo: &'a str,
        head: &'a str,
    ) -> BoxFuture<'a, Result<Vec<AgentPullRequest>, AgentPortError>> {
        Box::pin(async move {
            let prs = self
                .gh
                .open_prs_for_head_uncached(repo, head)
                .await
                .map_err(|e| AgentPortError::GitHub(e.to_string()))?;
            Ok(prs
                .into_iter()
                .map(|pr| map_pr_for_repo(pr, repo))
                .collect())
        })
    }

    fn create_pull_request<'a>(
        &'a self,
        repo: &'a str,
        title: &'a str,
        body: &'a str,
        head: &'a str,
        base: &'a str,
        draft: bool,
    ) -> BoxFuture<'a, Result<CreatedPullRequest, AgentPortError>> {
        Box::pin(async move {
            let pr = self
                .gh
                .create_pull_request(repo, title, body, head, base, draft)
                .await
                .map_err(|e| AgentPortError::GitHub(e.to_string()))?;
            Ok(CreatedPullRequest {
                number: pr.number,
                node_id: pr.node_id,
                is_draft: pr.draft,
                url: pr.html_url,
                head_sha: pr.head.sha,
            })
        })
    }

    fn mark_pr_ready_for_review<'a>(
        &'a self,
        node_id: Option<&'a str>,
    ) -> BoxFuture<'a, Result<DraftTransitionOutcome, AgentPortError>> {
        Box::pin(async move {
            self.gh
                .mark_pr_ready_for_review(node_id)
                .await
                .map_err(|e| AgentPortError::GitHub(e.to_string()))
        })
    }

    fn convert_pr_to_draft<'a>(
        &'a self,
        node_id: Option<&'a str>,
    ) -> BoxFuture<'a, Result<DraftTransitionOutcome, AgentPortError>> {
        Box::pin(async move {
            self.gh
                .convert_pr_to_draft(node_id)
                .await
                .map_err(|e| AgentPortError::GitHub(e.to_string()))
        })
    }

    fn request_pr_reviewers<'a>(
        &'a self,
        repo: &'a str,
        pr_number: u64,
        reviewer: &'a str,
    ) -> BoxFuture<'a, Result<ReviewRequestOutcome, AgentPortError>> {
        Box::pin(async move {
            self.gh
                .request_pr_reviewers(repo, pr_number, reviewer)
                .await
                .map_err(|e| AgentPortError::GitHub(e.to_string()))
        })
    }

    fn update_pull_request<'a>(
        &'a self,
        repo: &'a str,
        pr_number: u64,
        title: Option<&'a str>,
        body: Option<&'a str>,
    ) -> BoxFuture<'a, Result<(), AgentPortError>> {
        Box::pin(async move {
            self.gh
                .update_pull_request(repo, pr_number, title, body)
                .await
                .map_err(|e| AgentPortError::GitHub(e.to_string()))
        })
    }

    fn resolve_human_owner<'a>(
        &'a self,
        repo: &'a str,
        issue_number: u64,
        backlog_issue_number: Option<u64>,
        agent_logins: &'a [String],
    ) -> BoxFuture<'a, Result<HumanOwnerResolution, AgentPortError>> {
        Box::pin(async move {
            resolve_issue_human_owner(
                &self.gh,
                repo,
                issue_number,
                backlog_issue_number,
                agent_logins,
            )
            .await
            .map_err(|e| AgentPortError::GitHub(e.to_string()))
        })
    }

    fn get_pr_uncached<'a>(
        &'a self,
        repo: &'a str,
        pr_number: u64,
    ) -> BoxFuture<'a, Result<AgentPullRequestDetail, AgentPortError>> {
        Box::pin(async move {
            let raw = self
                .gh
                .get_pr_uncached(repo, pr_number)
                .await
                .map_err(|e| AgentPortError::GitHub(e.to_string()))?;
            Ok(map_pr_detail(raw, repo))
        })
    }

    fn get_pr_reviews<'a>(
        &'a self,
        repo: &'a str,
        pr_number: u64,
    ) -> BoxFuture<'a, Result<Vec<PrReview>, AgentPortError>> {
        Box::pin(async move {
            self.gh
                .get_pr_reviews(repo, pr_number)
                .await
                .map_err(|e| AgentPortError::GitHub(e.to_string()))
        })
    }

    fn get_pr_review_threads<'a>(
        &'a self,
        repo: &'a str,
        pr_number: u64,
    ) -> BoxFuture<'a, Result<Vec<PrReviewThread>, AgentPortError>> {
        Box::pin(async move {
            self.gh
                .get_pr_review_threads(repo, pr_number)
                .await
                .map_err(|e| AgentPortError::GitHub(e.to_string()))
        })
    }

    fn get_pr_review_comments<'a>(
        &'a self,
        repo: &'a str,
        pr_number: u64,
    ) -> BoxFuture<'a, Result<Vec<ReviewCommentSource>, AgentPortError>> {
        Box::pin(async move {
            self.gh
                .get_pr_review_comments(repo, pr_number)
                .await
                .map_err(|e| AgentPortError::GitHub(e.to_string()))
        })
    }

    fn submit_pr_review<'a>(
        &'a self,
        repo: &'a str,
        pr_number: u64,
        request: &'a ReviewSubmissionRequest,
    ) -> BoxFuture<'a, Result<ReviewSubmissionOutcome, AgentPortError>> {
        Box::pin(async move {
            self.gh
                .submit_pr_review(repo, pr_number, request)
                .await
                .map_err(|e| AgentPortError::GitHub(e.to_string()))
        })
    }

    fn dismiss_pr_review<'a>(
        &'a self,
        repo: &'a str,
        pr_number: u64,
        request: &'a ReviewDismissalRequest,
        policy: &'a TrustedActorPolicy,
    ) -> BoxFuture<'a, Result<ReviewDismissalOutcome, AgentPortError>> {
        Box::pin(async move {
            self.gh
                .dismiss_pr_review(repo, pr_number, request, policy)
                .await
                .map_err(|e| AgentPortError::GitHub(e.to_string()))
        })
    }

    fn reply_to_review_thread<'a>(
        &'a self,
        _repo: &'a str,
        _pr_number: u64,
        thread_id: &'a str,
        body: &'a str,
    ) -> BoxFuture<'a, Result<(), AgentPortError>> {
        Box::pin(async move {
            self.gh
                .reply_to_review_thread(thread_id, body)
                .await
                .map_err(|e| AgentPortError::GitHub(e.to_string()))
        })
    }

    fn resolve_review_thread<'a>(
        &'a self,
        _repo: &'a str,
        _pr_number: u64,
        thread_id: &'a str,
    ) -> BoxFuture<'a, Result<(), AgentPortError>> {
        Box::pin(async move {
            self.gh
                .resolve_review_thread(thread_id)
                .await
                .map_err(|e| AgentPortError::GitHub(e.to_string()))
        })
    }

    fn get_pr_conversation_comments<'a>(
        &'a self,
        repo: &'a str,
        pr_number: u64,
    ) -> BoxFuture<'a, Result<Vec<PrConversationComment>, AgentPortError>> {
        Box::pin(async move {
            self.gh
                .get_pr_conversation_comments(repo, pr_number)
                .await
                .map_err(|e| AgentPortError::GitHub(e.to_string()))
        })
    }

    fn get_needs_human_unlabel_events<'a>(
        &'a self,
        repo: &'a str,
        pr_number: u64,
    ) -> BoxFuture<'a, Result<Vec<NeedsHumanUnlabelEvent>, AgentPortError>> {
        Box::pin(async move {
            self.gh
                .get_needs_human_unlabel_events(repo, pr_number)
                .await
                .map_err(|e| AgentPortError::GitHub(e.to_string()))
        })
    }

    fn review_wait_history<'a>(
        &'a self,
        repo: &'a str,
        pr: u64,
        issue: u64,
    ) -> BoxFuture<'a, Result<ReviewWaitHistory, AgentPortError>> {
        Box::pin(async move {
            self.gh
                .review_wait_history(repo, pr, issue)
                .await
                .map_err(|e| AgentPortError::GitHub(e.to_string()))
        })
    }

    fn needs_human_history<'a>(
        &'a self,
        repo: &'a str,
        number: u64,
    ) -> BoxFuture<'a, Result<Vec<NeedsHumanEvent>, AgentPortError>> {
        Box::pin(async move {
            self.gh
                .needs_human_history(repo, number)
                .await
                .map_err(|e| AgentPortError::GitHub(e.to_string()))
        })
    }

    fn user_has_write_permission<'a>(
        &'a self,
        repo: &'a str,
        username: &'a str,
    ) -> BoxFuture<'a, Result<bool, AgentPortError>> {
        Box::pin(async move {
            self.gh
                .user_has_write_permission(repo, username)
                .await
                .map_err(|e| AgentPortError::GitHub(e.to_string()))
        })
    }

    fn upsert_check_run<'a>(
        &'a self,
        repo: &'a str,
        request: &'a CheckRunRequest<'a>,
    ) -> BoxFuture<'a, Result<CheckRunResult, CheckRunError>> {
        Box::pin(async move {
            self.gh
                .upsert_check_run(repo, request)
                .await
                .map_err(|err| CheckRunError {
                    http_status: match err {
                        GhError::ApiStatus { status_code, .. } => Some(status_code),
                        _ => None,
                    },
                    details: err.to_string(),
                })
        })
    }

    fn get_check_runs<'a>(
        &'a self,
        repo: &'a str,
        git_ref: &'a str,
        include_commit_statuses: bool,
        mode: CiReadMode,
    ) -> BoxFuture<'a, Result<Vec<CheckRunInfo>, AgentPortError>> {
        Box::pin(async move {
            self.gh
                .get_check_runs_info_with_mode(repo, git_ref, include_commit_statuses, mode)
                .await
                .map_err(|e| AgentPortError::GitHub(e.to_string()))
        })
    }

    fn get_failed_run_logs<'a>(
        &'a self,
        repo: &'a str,
        run_id: u64,
    ) -> BoxFuture<'a, Result<String, AgentPortError>> {
        Box::pin(async move {
            self.gh
                .get_failed_run_logs(repo, run_id)
                .await
                .map_err(|e| AgentPortError::GitHub(e.to_string()))
        })
    }

    fn get_workflow_run_attempt<'a>(
        &'a self,
        repo: &'a str,
        run_id: u64,
    ) -> BoxFuture<'a, Result<u32, AgentPortError>> {
        Box::pin(async move {
            self.gh
                .get_workflow_run_attempt(repo, run_id)
                .await
                .map_err(|e| AgentPortError::GitHub(e.to_string()))
        })
    }

    fn rerun_failed_workflow<'a>(
        &'a self,
        repo: &'a str,
        run_id: u64,
    ) -> BoxFuture<'a, Result<(), AgentPortError>> {
        Box::pin(async move {
            self.gh
                .rerun_failed_workflow(repo, run_id)
                .await
                .map_err(|e| AgentPortError::GitHub(e.to_string()))
        })
    }

    fn merge_pull_request<'a>(
        &'a self,
        repo: &'a str,
        pr_number: u64,
        strategy: MergeStrategy,
        expected_head_sha: &'a str,
    ) -> BoxFuture<'a, Result<MergePullRequestResult, AgentPortError>> {
        Box::pin(async move {
            self.gh
                .merge_pull_request(repo, pr_number, strategy, expected_head_sha)
                .await
                .map_err(|e| {
                    if e.is_ambiguous_write() {
                        AgentPortError::AmbiguousMerge(e.to_string())
                    } else {
                        AgentPortError::GitHub(e.to_string())
                    }
                })
        })
    }

    fn close_issue<'a>(
        &'a self,
        repo: &'a str,
        issue_number: u64,
    ) -> BoxFuture<'a, Result<(), AgentPortError>> {
        Box::pin(async move {
            self.gh
                .close_issue(repo, issue_number)
                .await
                .map_err(|e| AgentPortError::GitHub(e.to_string()))
        })
    }

    fn close_superseded_issue<'a>(
        &'a self,
        repo: &'a str,
        issue_number: u64,
    ) -> BoxFuture<'a, Result<(), AgentPortError>> {
        Box::pin(async move {
            self.gh
                .close_issue_with_reason(repo, issue_number, "not_planned")
                .await
                .map_err(|e| AgentPortError::GitHub(e.to_string()))
        })
    }

    fn list_issues_updated_since<'a>(
        &'a self,
        repo: &'a str,
        posted: DateTime<Utc>,
    ) -> BoxFuture<'a, Result<Vec<AgentIssue>, AgentPortError>> {
        Box::pin(async move {
            let issues = self
                .gh
                .list_issues_updated_since(repo, posted)
                .await
                .map_err(|e| AgentPortError::GitHub(e.to_string()))?;
            Ok(issues.into_iter().map(map_issue).collect())
        })
    }

    fn create_decomposition_child<'a>(
        &'a self,
        repo: &'a str,
        title: &'a str,
        body: &'a str,
        labels: &'a [String],
        issue_type: Option<&'a str>,
    ) -> BoxFuture<'a, Result<CreatedIssue, AgentPortError>> {
        Box::pin(async move {
            self.gh
                .create_issue_with_options(
                    repo,
                    title,
                    body,
                    labels,
                    IssueCreation {
                        issue_type,
                        ..Default::default()
                    },
                )
                .await
                .map_err(|e| AgentPortError::GitHub(e.to_string()))
        })
    }

    fn apply_issue_link<'a>(
        &'a self,
        repo: &'a str,
        link: IssueLinkMutation,
    ) -> BoxFuture<'a, Result<(), AgentPortError>> {
        Box::pin(async move {
            match link {
                IssueLinkMutation::AddSubIssue { parent, child_id } => {
                    self.gh.add_sub_issue(repo, parent, child_id).await
                }
                IssueLinkMutation::AddBlockedBy { issue, blocker_id } => {
                    self.gh.add_blocked_by(repo, issue, blocker_id).await
                }
                IssueLinkMutation::RemoveBlockedBy { issue, blocker_id } => {
                    self.gh.remove_blocked_by(repo, issue, blocker_id).await
                }
            }
            .map(|_| ())
            .map_err(|e| AgentPortError::GitHub(e.to_string()))
        })
    }

    fn create_issue_once<'a>(
        &'a self,
        repo: &'a str,
        title: &'a str,
        body: &'a str,
        labels: &'a [String],
        assignees: &'a [String],
    ) -> BoxFuture<'a, Result<CreatedIssue, AgentPortError>> {
        Box::pin(async move {
            self.gh
                .create_issue_with_options(
                    repo,
                    title,
                    body,
                    labels,
                    IssueCreation {
                        assignees,
                        ..Default::default()
                    },
                )
                .await
                .map_err(|e| AgentPortError::GitHub(e.to_string()))
        })
    }

    fn create_issue<'a>(
        &'a self,
        repo: &'a str,
        title: &'a str,
        body: &'a str,
        labels: &'a [String],
        assignees: &'a [String],
    ) -> BoxFuture<'a, Result<CreatedIssue, AgentPortError>> {
        Box::pin(async move {
            self.gh
                .create_issue(repo, title, body, labels, assignees)
                .await
                .map_err(|e| AgentPortError::GitHub(e.to_string()))
        })
    }

    fn workflow_push_capability<'a>(
        &'a self,
        repo: &'a str,
    ) -> BoxFuture<'a, WorkflowPushCapability> {
        Box::pin(self.gh.workflow_push_capability(repo))
    }

    fn current_git_push_token(
        &self,
    ) -> BoxFuture<'_, Result<Option<fabrica_core::secret::SecretString>, AgentPortError>> {
        Box::pin(async move {
            self.gh
                .current_token()
                .await
                .map_err(|e| AgentPortError::GitHub(e.to_string()))
        })
    }
}

/// Concrete [`BacklogPort`] adapter wrapping [`PrerequisiteResolver`] and [`BacklogCoordinator`].
pub struct GitHubBacklogAdapter<E: GhExecutor, R: LockRuntime + Clone = SystemLockRuntime> {
    gh: Arc<GhClient<E>>,
    telemetry: Arc<dyn TelemetrySink>,
    metrics: Arc<dyn MetricsSinkPort>,
    holder: String,
    run_id: String,
    default_branch: Option<String>,
    runtime: R,
}

impl<E: GhExecutor> GitHubBacklogAdapter<E, SystemLockRuntime> {
    pub fn new(
        gh: Arc<GhClient<E>>,
        telemetry: Arc<dyn TelemetrySink>,
        metrics: Arc<dyn MetricsSinkPort>,
        holder: impl Into<String>,
        run_id: impl Into<String>,
        default_branch: Option<String>,
    ) -> Self {
        Self::with_runtime(
            gh,
            telemetry,
            metrics,
            holder,
            run_id,
            default_branch,
            SystemLockRuntime,
        )
    }
}

impl<E: GhExecutor, R: LockRuntime + Clone> GitHubBacklogAdapter<E, R> {
    fn coordinator(
        &self,
        repo: &str,
        target: &BacklogTarget,
        config: &FabricaConfig,
        corr: &CorrelationContext,
    ) -> Result<BacklogCoordinator<'_, E, R>, AgentPortError> {
        Ok(BacklogCoordinator::with_runtime(
            &self.gh,
            repo,
            require_issue_target(target)?,
            self.default_branch.clone(),
            config.locks.clone(),
            self.holder.clone(),
            self.run_id.clone(),
            self.telemetry.as_ref(),
            self.metrics.as_ref(),
            corr.clone(),
            self.runtime.clone(),
        )
        .with_dependency_source(config.backlog.dependency_source)
        .with_trusted_actor_policy(config.trusted_actor_policy(&self.holder)))
    }

    fn report_schema_error(
        &self,
        corr: &CorrelationContext,
        backlog_issue_number: u64,
        error: &BacklogSchemaError,
    ) {
        let mut fields = Map::new();
        fields.insert("backlog_issue".to_string(), json!(backlog_issue_number));
        fields.insert("reason_code".to_string(), json!(error.reason_code()));
        fields.insert("details".to_string(), json!(error.details()));
        self.telemetry.emit(LogRecord::new(
            LogLevel::Error,
            events::BACKLOG_SCHEMA_ERROR,
            corr,
            Utc::now(),
            fields,
        ));
    }

    #[allow(clippy::too_many_arguments)]
    pub fn with_runtime(
        gh: Arc<GhClient<E>>,
        telemetry: Arc<dyn TelemetrySink>,
        metrics: Arc<dyn MetricsSinkPort>,
        holder: impl Into<String>,
        run_id: impl Into<String>,
        default_branch: Option<String>,
        runtime: R,
    ) -> Self {
        Self {
            gh,
            telemetry,
            metrics,
            holder: holder.into(),
            run_id: run_id.into(),
            default_branch,
            runtime,
        }
    }
}

fn require_issue_target(target: &BacklogTarget) -> Result<u64, AgentPortError> {
    match target {
        BacklogTarget::Issue { issue_number } => Ok(*issue_number),
        BacklogTarget::ProjectV2 { .. } => Err(AgentPortError::Backlog(format!(
            "GitHubBacklogAdapter only supports BacklogTarget::Issue, got {target}"
        ))),
    }
}

pub(crate) async fn scan_document<E: GhExecutor>(
    mut resolver: PrerequisiteResolver<'_, E>,
    doc: &BacklogDocument,
) -> Result<BacklogScanSnapshot, GhError> {
    resolver.prefetch_for_backlog(doc).await?;
    let report = resolver.evaluate_backlog(doc).await?;
    let mut closed_items = Vec::new();
    let mut closed_issue_numbers = BTreeSet::new();
    for (_, valid) in doc.valid_rows() {
        let live_state = resolver.resolve_issue_state(valid.issue_number).await?;
        if matches!(
            evaluate_live_prerequisite_state(&live_state),
            PrerequisiteStateEvaluation::Satisfied
        ) {
            closed_issue_numbers.insert(valid.issue_number);
            closed_items.push(ClosedBacklogItem {
                issue_number: valid.issue_number,
                had_owner: valid.owner.is_some(),
                outcome: valid.outcome.clone(),
            });
        }
    }
    let active_owner_issues = doc
        .rows
        .iter()
        .filter(|r| r.conwip_owner.is_some())
        .filter_map(fabrica_core::backlog::BacklogRow::parsed_issue_number)
        .collect();
    let eligible_items = report
        .eligible_issues
        .into_iter()
        .filter(|issue_number| !closed_issue_numbers.contains(issue_number))
        .map(|issue_number| EligibleBacklogItem {
            issue_number,
            subsystems: doc
                .find_valid_row(issue_number)
                .map_or_default(|(_, _, v)| v.subsystems.clone()),
        })
        .collect();
    Ok(BacklogScanSnapshot {
        active_owner_count: report.active_owner_count,
        active_owner_issues,
        eligible_items,
        closed_items,
        malformed_row_count: report.malformed_row_count,
    })
}

impl<E: GhExecutor + 'static, R: LockRuntime + Clone + 'static> BacklogPort
    for GitHubBacklogAdapter<E, R>
{
    fn list_labeled_backlog_items<'a>(
        &'a self,
        repo: &'a str,
        target: &'a BacklogTarget,
        label: &'a str,
    ) -> BoxFuture<'a, Result<Vec<LabeledBacklogItem>, AgentPortError>> {
        Box::pin(async move {
            let backlog = require_issue_target(target)?;
            let (issues, _) = self
                .gh
                .list_open_issues_by_label(repo, label)
                .await
                .map_err(|e| AgentPortError::GitHub(e.to_string()))?;
            if issues.is_empty() {
                return Ok(Vec::new());
            }
            let mut labeled: BTreeMap<_, _> = issues
                .into_iter()
                .map(|issue| (issue.number, issue.labels))
                .collect();
            let issue = self
                .gh
                .get_issue(repo, backlog)
                .await
                .map_err(|e| AgentPortError::Backlog(e.to_string()))?;
            let Ok(doc) =
                parse_backlog_document(issue.body.as_deref().unwrap_or_default(), Some(repo))
            else {
                return Ok(Vec::new());
            };
            Ok(doc
                .valid_rows()
                .filter(|(_, row)| row.issue_number != backlog)
                .filter_map(|(_, row)| {
                    let labels = labeled.remove(&row.issue_number)?;
                    Some(LabeledBacklogItem {
                        row: row.clone(),
                        labels: labels.into_iter().map(|label| label.name).collect(),
                    })
                })
                .collect())
        })
    }

    fn prerequisite_edges<'a>(
        &'a self,
        repo: &'a str,
        target: &'a BacklogTarget,
    ) -> BoxFuture<'a, Result<std::collections::BTreeMap<u64, Vec<u64>>, AgentPortError>> {
        Box::pin(async move {
            let (issue, _) = self
                .gh
                .get_issue_uncached(repo, require_issue_target(target)?)
                .await
                .map_err(|e| AgentPortError::Backlog(e.to_string()))?;
            let doc = parse_backlog_document(issue.body.as_deref().unwrap_or_default(), Some(repo))
                .map_err(|e| AgentPortError::Backlog(e.details().to_string()))?;
            Ok(doc.prerequisite_edges())
        })
    }

    fn scan_backlog<'a>(
        &'a self,
        repo: &'a str,
        target: &'a BacklogTarget,
        dependency_source: DependencySource,
        corr: &'a CorrelationContext,
    ) -> BoxFuture<'a, Result<BacklogScanResult, AgentPortError>> {
        Box::pin(async move {
            let backlog_issue_number = require_issue_target(target)?;
            let issue = self
                .gh
                .get_issue(repo, backlog_issue_number)
                .await
                .map_err(|e| AgentPortError::Backlog(e.to_string()))?;
            let body = issue.body.unwrap_or_default();

            let doc = match parse_backlog_document(&body, Some(repo)) {
                Ok(doc) => doc,
                Err(schema_err) => {
                    self.report_schema_error(corr, backlog_issue_number, &schema_err);
                    return Ok(BacklogScanResult::MarkdownSchemaError(schema_err));
                }
            };

            let resolver = PrerequisiteResolver::new(
                &self.gh,
                repo,
                target,
                self.telemetry.as_ref(),
                corr.clone(),
            )
            .with_dependency_source(dependency_source);
            let scan = scan_document(resolver, &doc)
                .await
                .map_err(|e| AgentPortError::Backlog(e.to_string()))?;
            Ok(BacklogScanResult::Ready(
                scan,
                BacklogOwners::from_document(&doc),
            ))
        })
    }

    fn apply_mutation<'a>(
        &'a self,
        repo: &'a str,
        target: &'a BacklogTarget,
        config: &'a FabricaConfig,
        mutation: &'a BacklogMutation,
        corr: &'a CorrelationContext,
    ) -> BoxFuture<'a, Result<BacklogMutationStatus, AgentPortError>> {
        self.apply_claim_mutation(
            repo,
            target,
            config,
            mutation,
            ClaimCheck::Priority {
                extra_pr_only_count: 0,
            },
            corr,
        )
    }

    fn apply_handoff_mutation<'a>(
        &'a self,
        repo: &'a str,
        target: &'a BacklogTarget,
        config: &'a FabricaConfig,
        mutation: &'a BacklogMutation,
        guard: &'a dyn fabrica_core::agent::HandoffGuard,
        corr: &'a CorrelationContext,
    ) -> BoxFuture<'a, Result<BacklogMutationStatus, AgentPortError>> {
        Box::pin(async move {
            self.coordinator(repo, target, config, corr)?
                .with_handoff_guard(guard)
                .apply_mutation(mutation)
                .await
                .map(map_mutation_outcome)
                .map_err(|e| AgentPortError::Backlog(e.to_string()))
        })
    }

    fn apply_claim_mutation<'a>(
        &'a self,
        repo: &'a str,
        target: &'a BacklogTarget,
        config: &'a FabricaConfig,
        mutation: &'a BacklogMutation,
        check: ClaimCheck<'a>,
        corr: &'a CorrelationContext,
    ) -> BoxFuture<'a, Result<BacklogMutationStatus, AgentPortError>> {
        Box::pin(async move {
            let mut coordinator = self.coordinator(repo, target, config, corr)?;
            if matches!(mutation, BacklogMutation::Claim { .. }) {
                coordinator = match check {
                    ClaimCheck::Priority {
                        extra_pr_only_count,
                    } => coordinator.with_claim_conwip(ClaimConwipLimit {
                        max_active_backlog_items: config.limits.max_active_backlog_items as usize,
                        extra_pr_only_count,
                    }),
                    ClaimCheck::Guarded(guard) => coordinator.with_claim_guard(guard),
                };
            }
            let outcome = coordinator
                .apply_mutation(mutation)
                .await
                .map_err(|e| AgentPortError::Backlog(e.to_string()))?;
            Ok(map_mutation_outcome(outcome))
        })
    }

    fn tier1_backlog<'a>(
        &'a self,
        repo: &'a str,
        target: &'a BacklogTarget,
        owner_login: &'a str,
    ) -> BoxFuture<'a, Result<Tier1Backlog, AgentPortError>> {
        Box::pin(async move {
            let backlog_issue_number = require_issue_target(target)?;
            let issue = self
                .gh
                .get_issue(repo, backlog_issue_number)
                .await
                .map_err(|e| AgentPortError::Backlog(e.to_string()))?;
            let body = issue.body.unwrap_or_default();
            match parse_backlog_document(&body, Some(repo)) {
                Ok(doc) => Ok(Tier1Backlog::from_document(&doc, owner_login)),
                Err(error) => {
                    let corr = CorrelationContext {
                        repo: repo.into(),
                        agent: self.holder.clone(),
                        run_id: self.run_id.clone(),
                        ..Default::default()
                    };
                    self.report_schema_error(&corr, backlog_issue_number, &error);
                    // Without a usable table, existing PRs can still resume by authorship.
                    Ok(Tier1Backlog::default())
                }
            }
        })
    }

    fn probe_work_graph_capabilities<'a>(
        &'a self,
        repo: &'a str,
    ) -> BoxFuture<'a, Result<WorkGraphCapabilities, AgentPortError>> {
        Box::pin(async move {
            self.gh
                .probe_work_graph_capabilities(repo)
                .await
                .map_err(|e| AgentPortError::Backlog(e.to_string()))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gh::{GhCommandOutput, GhError};
    use fabrica_core::secret::SecretRedactor;
    use fabrica_core::telemetry::{NoopMetricsSinkPort, NoopTelemetrySink};
    use std::path::Path;
    use std::sync::Mutex;

    struct ScanBacklogExecutor {
        backlog_body: String,
        graphql_response: serde_json::Value,
        endpoints: Arc<Mutex<Vec<String>>>,
    }

    impl GhExecutor for ScanBacklogExecutor {
        fn exec(
            &self,
            args: &[String],
            _cwd: Option<&Path>,
            _env_overrides: &[(String, String)],
            _env_removals: &[String],
        ) -> impl std::future::Future<Output = Result<GhCommandOutput, GhError>> + Send {
            let endpoint = args
                .iter()
                .find(|a| a.starts_with("/repos/") || a.as_str() == "/graphql")
                .cloned()
                .unwrap_or_default();
            self.endpoints.lock().unwrap().push(endpoint.clone());

            let body = if endpoint == "/repos/example-org/example-repo/issues/1" {
                json!({
                    "number": 1,
                    "title": "Backlog",
                    "body": self.backlog_body,
                    "state": "open",
                    "labels": [],
                    "assignees": []
                })
            } else if endpoint == "/graphql" {
                self.graphql_response.clone()
            } else if endpoint
                == "/repos/example-org/example-repo/issues?state=open&labels=needs-clarification&per_page=100"
            {
                json!([
                    {"number":14,"title":"Blocked","state":"open","labels":[{"name":"needs-clarification"}],"assignees":[]},
                    {"number":99,"title":"Not in backlog","state":"open","labels":[{"name":"needs-clarification"}],"assignees":[]}
                ])
            } else {
                panic!("unexpected sequential per-row REST call during scan_backlog: {endpoint}");
            };

            std::future::ready(Ok(GhCommandOutput {
                status_code: 0,
                stdout: format!(
                    "HTTP/2.0 200 OK\r\nDate: Thu, 10 Dec 2026 22:00:00 GMT\r\n\r\n{body}"
                ),
                stderr: String::new(),
            }))
        }
    }

    #[tokio::test]
    async fn scan_backlog_batches_row_and_prereq_lookups_in_one_graphql_request() {
        let backlog_body = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 10 | #10 Open eligible after completed prereq | `core` | | Ready | #100 |
| 11 | #11 Closed completed row (reconcilable) | `core` | `@agent-alpha` | In progress | None |
| 12 | #12 Closed legacy null row (reconcilable) | `core` | | Ready | None |
| 13 | #13 Closed not_planned row (not reconcilable) | `core` | | Ready | None |
| 14 | #14 Blocked by PR prereq | `core` | | Blocked | #101 |
| 15 | #15 Blocked by missing prereq | `core` | | Blocked | #102 |
";
        let empty_blocked_by = json!({
            "totalCount": 0,
            "pageInfo": { "hasNextPage": false, "endCursor": null },
            "nodes": []
        });
        let graphql_response = json!({
            "data": {
                "repository": {
                    "i10": { "__typename": "Issue", "state": "OPEN", "stateReason": null, "blockedBy": empty_blocked_by },
                    "i11": { "__typename": "Issue", "state": "CLOSED", "stateReason": "COMPLETED", "blockedBy": empty_blocked_by },
                    "i12": { "__typename": "Issue", "state": "CLOSED", "stateReason": null, "blockedBy": empty_blocked_by },
                    "i13": { "__typename": "Issue", "state": "CLOSED", "stateReason": "NOT_PLANNED", "blockedBy": empty_blocked_by },
                    "i14": { "__typename": "Issue", "state": "OPEN", "stateReason": null, "blockedBy": empty_blocked_by },
                    "i15": { "__typename": "Issue", "state": "OPEN", "stateReason": null, "blockedBy": empty_blocked_by },
                    "i100": { "__typename": "Issue", "state": "CLOSED", "stateReason": "COMPLETED", "blockedBy": empty_blocked_by },
                    "i101": { "__typename": "PullRequest" },
                    "i102": null
                }
            }
        });

        let endpoints = Arc::new(Mutex::new(Vec::new()));
        let gh = Arc::new(
            GhClient::with_executor(
                ScanBacklogExecutor {
                    backlog_body: backlog_body.to_string(),
                    graphql_response,
                    endpoints: Arc::clone(&endpoints),
                },
                None,
                SecretRedactor::new(),
            )
            .without_sleep(),
        );

        let adapter = GitHubBacklogAdapter::new(
            gh,
            Arc::new(NoopTelemetrySink),
            Arc::new(NoopMetricsSinkPort),
            "agent-alpha",
            "run-scan-1",
            Some("main".to_string()),
        );
        let corr = CorrelationContext {
            agent: "agent-alpha".to_string(),
            repo: "example-org/example-repo".to_string(),
            run_id: "run-scan-1".to_string(),
            ..Default::default()
        };

        let target = BacklogTarget::Issue { issue_number: 1 };
        let result = adapter
            .scan_backlog(
                "example-org/example-repo",
                &target,
                DependencySource::Merged,
                &corr,
            )
            .await
            .unwrap();

        let BacklogScanResult::Ready(snapshot, owners) = result else {
            panic!("expected BacklogScanResult::Ready");
        };
        assert_eq!(
            owners.0,
            [(
                "agent-alpha".into(),
                EligibleBacklogItem {
                    issue_number: 11,
                    subsystems: vec!["core".into()],
                }
            )]
        );

        // Only #10 and #13 are eligible open/non-reconcilable unclaimed rows (#12 is closed completed/null so excluded).
        let eligible_numbers: Vec<u64> = snapshot
            .eligible_items
            .iter()
            .map(|i| i.issue_number)
            .collect();
        assert_eq!(eligible_numbers, vec![10, 13]);

        // #11 (CLOSED COMPLETED) and #12 (CLOSED null) are reconcilable; #13 (NOT_PLANNED) is not.
        let closed_numbers: Vec<u64> = snapshot
            .closed_items
            .iter()
            .map(|i| i.issue_number)
            .collect();
        assert_eq!(closed_numbers, vec![11, 12]);
        assert!(snapshot.closed_items[0].had_owner);
        assert!(!snapshot.closed_items[1].had_owner);

        // Exactly 2 calls total: 1 GET for the backlog issue + 1 batched POST /graphql.
        let recorded = endpoints.lock().unwrap().clone();
        assert_eq!(
            recorded,
            vec![
                "/repos/example-org/example-repo/issues/1".to_string(),
                "/graphql".to_string(),
            ]
        );

        // Human decisions are independent of prerequisites, but still scoped to valid rows.
        let labeled = adapter
            .list_labeled_backlog_items("example-org/example-repo", &target, "needs-clarification")
            .await
            .unwrap();
        assert_eq!(labeled.len(), 1);
        assert_eq!(labeled[0].row.issue_number, 14);
        assert_eq!(labeled[0].row.subsystems, ["core"]);
        assert_eq!(labeled[0].row.outcome, "Blocked");
        assert_eq!(labeled[0].labels, ["needs-clarification"]);
    }

    #[tokio::test]
    async fn github_backlog_adapter_rejects_project_v2_target() {
        let endpoints = Arc::new(Mutex::new(Vec::new()));
        let gh = Arc::new(
            GhClient::with_executor(
                ScanBacklogExecutor {
                    backlog_body: String::new(),
                    graphql_response: json!({}),
                    endpoints: Arc::clone(&endpoints),
                },
                None,
                SecretRedactor::new(),
            )
            .without_sleep(),
        );
        let adapter = GitHubBacklogAdapter::new(
            gh,
            Arc::new(NoopTelemetrySink),
            Arc::new(NoopMetricsSinkPort),
            "agent-alpha",
            "run-scan-project",
            Some("main".to_string()),
        );
        let corr = CorrelationContext::default();
        let target = BacklogTarget::ProjectV2 {
            owner: fabrica_core::agent::ProjectOwner::Organization("example-org".to_string()),
            number: 5,
        };

        let scan_err = adapter
            .scan_backlog(
                "example-org/example-repo",
                &target,
                DependencySource::Merged,
                &corr,
            )
            .await
            .unwrap_err();
        assert!(scan_err.to_string().contains("BacklogTarget::Issue"));

        let list_err = adapter
            .list_owned_backlog_issues("example-org/example-repo", &target, "agent-alpha")
            .await
            .unwrap_err();
        assert!(list_err.to_string().contains("BacklogTarget::Issue"));
        assert!(endpoints.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn scan_backlog_propagates_dependency_source_across_merged_table_and_native() {
        // #10 has Markdown Prerequisite #100 (OPEN) and no native blockers.
        // #11 has Markdown Prerequisite None and native blockedBy #101 (OPEN).
        let backlog_body = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 10 | #10 Table-blocked only | `backlog` | | Blocked | #100 |
| 11 | #11 Native-blocked only | `backlog` | | Blocked | None |
";
        let repo = "example-org/example-repo";
        let graphql_response = json!({
            "data": {
                "repository": {
                    "i10": {
                        "__typename": "Issue", "state": "OPEN", "stateReason": null,
                        "blockedBy": { "totalCount": 0, "pageInfo": { "hasNextPage": false, "endCursor": null }, "nodes": [] }
                    },
                    "i11": {
                        "__typename": "Issue", "state": "OPEN", "stateReason": null,
                        "blockedBy": {
                            "totalCount": 1,
                            "pageInfo": { "hasNextPage": false, "endCursor": null },
                            "nodes": [
                                { "number": 101, "state": "OPEN", "stateReason": null, "repository": { "nameWithOwner": repo } }
                            ]
                        }
                    },
                    "i100": {
                        "__typename": "Issue", "state": "OPEN", "stateReason": null,
                        "blockedBy": { "totalCount": 0, "pageInfo": { "hasNextPage": false, "endCursor": null }, "nodes": [] }
                    },
                    "i101": {
                        "__typename": "Issue", "state": "OPEN", "stateReason": null,
                        "blockedBy": { "totalCount": 0, "pageInfo": { "hasNextPage": false, "endCursor": null }, "nodes": [] }
                    }
                }
            }
        });

        let target = BacklogTarget::Issue { issue_number: 1 };
        let corr = CorrelationContext {
            agent: "agent-alpha".to_string(),
            repo: repo.to_string(),
            run_id: "run-source".to_string(),
            ..Default::default()
        };

        for (source, expected_eligible) in [
            (DependencySource::Merged, Vec::<u64>::new()),
            (DependencySource::Table, vec![11]),
            (DependencySource::Native, vec![10]),
        ] {
            let endpoints = Arc::new(Mutex::new(Vec::new()));
            let gh = Arc::new(
                GhClient::with_executor(
                    ScanBacklogExecutor {
                        backlog_body: backlog_body.to_string(),
                        graphql_response: graphql_response.clone(),
                        endpoints,
                    },
                    None,
                    SecretRedactor::new(),
                )
                .without_sleep(),
            );
            let adapter = GitHubBacklogAdapter::new(
                gh,
                Arc::new(NoopTelemetrySink),
                Arc::new(NoopMetricsSinkPort),
                "agent-alpha",
                "run-source",
                Some("main".to_string()),
            );

            let BacklogScanResult::Ready(snapshot, _) = adapter
                .scan_backlog(repo, &target, source, &corr)
                .await
                .unwrap()
            else {
                panic!("expected BacklogScanResult::Ready for {source}");
            };
            let eligible: Vec<u64> = snapshot
                .eligible_items
                .into_iter()
                .map(|i| i.issue_number)
                .collect();
            assert_eq!(eligible, expected_eligible, "mismatch for {source}");
        }
    }

    #[test]
    fn map_pr_hydrates_author_user_type_and_fork_provenance() {
        use crate::gh::{GhGitRef, GhGitRefRepo, GhUser};

        let make_raw =
            |user_type: &str, head_repo: Option<&str>, base_repo: Option<&str>| GhPullRequest {
                number: 77,
                node_id: Some("PR_77".into()),
                draft: true,
                title: "feat: test".to_string(),
                body: Some("Closes #10".to_string()),
                state: "open".to_string(),
                user: Some(GhUser {
                    login: "octo-agent-beatriz[bot]".to_string(),
                    user_type: Some(user_type.to_string()),
                }),
                head: GhGitRef {
                    ref_name: "issue/10-test".to_string(),
                    sha: "a".repeat(40),
                    repo: head_repo.map(|r| GhGitRefRepo {
                        full_name: r.to_string(),
                    }),
                },
                base: GhGitRef {
                    ref_name: "main".to_string(),
                    sha: "b".repeat(40),
                    repo: base_repo.map(|r| GhGitRefRepo {
                        full_name: r.to_string(),
                    }),
                },
                labels: vec![],
                assignees: vec![],
                mergeable: None,
                mergeable_state: None,
                review_decision: None,
                head_pusher: None,
                closing_issues: None,
                created_at: None,
            };

        let same_repo = map_pr(make_raw("Bot", Some("octo/demo"), Some("OCTO/DEMO")));
        assert!(same_repo.is_draft);
        assert_eq!(same_repo.node_id.as_deref(), Some("PR_77"));
        assert_eq!(same_repo.author_user_type, Some(ActorUserType::Bot));
        assert!(!same_repo.is_fork);

        let fork_pr = map_pr(make_raw("User", Some("outsider/demo"), Some("octo/demo")));
        assert_eq!(fork_pr.author_user_type, Some(ActorUserType::User));
        assert!(fork_pr.is_fork);

        // Deleted fork (`head.repo == null` while `base.repo != null`) fails closed as a fork.
        let deleted_fork = map_pr(make_raw("User", None, Some("octo/demo")));
        assert!(deleted_fork.is_fork);
    }
}
