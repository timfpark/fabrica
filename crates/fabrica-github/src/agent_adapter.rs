use crate::backlog::{BacklogCoordinator, BacklogMutationOutcome};
use crate::backlog_lock::{LockRuntime, SystemLockRuntime};
use crate::gh::{GhClient, GhExecutor, GhIssue, GhPullRequest};
use crate::prerequisites::PrerequisiteResolver;
use crate::routing::resolve_issue_human_owner;
use chrono::{DateTime, Utc};
use fabrica_core::agent::{
    AgentIssue, AgentIssueComment, AgentPortError, AgentPullRequest, BacklogMutationStatus,
    BacklogPort, BacklogScanResult, BacklogScanSnapshot, CreatedPullRequest, EligibleBacklogItem,
    GitHubAgentPort, IssueAssignmentEvent,
};
use fabrica_core::backlog::{BacklogMutation, parse_backlog_document};
use fabrica_core::config::{FabricaConfig, LogLevel};
use fabrica_core::copilot::BoxFuture;
use fabrica_core::routing::{HumanOwnerResolution, NEEDS_TRIAGE_LABEL};
use fabrica_core::telemetry::{
    CorrelationContext, LogRecord, MetricsSinkPort, TelemetrySink, events,
};
use serde_json::{Map, json};
use std::collections::BTreeSet;
use std::sync::Arc;

fn map_issue(raw: GhIssue) -> AgentIssue {
    let author = raw.author();
    AgentIssue {
        number: raw.number,
        title: raw.title,
        body: raw.body.unwrap_or_default(),
        state: raw.state,
        created_at: raw.created_at,
        author,
        labels: raw.labels.into_iter().map(|l| l.name).collect(),
        assignees: raw.assignees.into_iter().map(|a| a.login).collect(),
        is_pull_request: raw.pull_request.is_some(),
    }
}

fn map_pr(raw: GhPullRequest) -> AgentPullRequest {
    AgentPullRequest {
        number: raw.number,
        title: raw.title,
        body: raw.body.unwrap_or_default(),
        state: raw.state,
        head_ref: raw.head.ref_name,
        head_sha: raw.head.sha,
        base_ref: raw.base.ref_name,
        author: raw.user.map(|u| u.login),
        labels: raw.labels.into_iter().map(|l| l.name).collect(),
        assignees: raw.assignees.into_iter().map(|a| a.login).collect(),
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
            let events = self
                .gh
                .get_issue_unlabel_events(repo, issue_number)
                .await
                .map_err(|e| AgentPortError::GitHub(e.to_string()))?;
            let latest = events
                .into_iter()
                .filter(|ev| ev.label.eq_ignore_ascii_case(NEEDS_TRIAGE_LABEL))
                .filter_map(|ev| ev.created_at)
                .max();
            Ok(latest)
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

    fn comment_issue<'a>(
        &'a self,
        repo: &'a str,
        issue_number: u64,
        body: &'a str,
    ) -> BoxFuture<'a, Result<(), AgentPortError>> {
        Box::pin(async move {
            self.gh
                .comment_issue(repo, issue_number, body)
                .await
                .map_err(|e| AgentPortError::GitHub(e.to_string()))?;
            Ok(())
        })
    }

    fn create_pull_request<'a>(
        &'a self,
        repo: &'a str,
        title: &'a str,
        body: &'a str,
        head: &'a str,
        base: &'a str,
    ) -> BoxFuture<'a, Result<CreatedPullRequest, AgentPortError>> {
        Box::pin(async move {
            let pr = self
                .gh
                .create_pull_request(repo, title, body, head, base)
                .await
                .map_err(|e| AgentPortError::GitHub(e.to_string()))?;
            Ok(CreatedPullRequest {
                number: pr.number,
                url: pr.html_url,
                head_sha: pr.head.sha,
            })
        })
    }

    fn resolve_human_owner<'a>(
        &'a self,
        repo: &'a str,
        issue_number: u64,
        backlog_issue_number: u64,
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

impl<E: GhExecutor + 'static, R: LockRuntime + Clone + 'static> BacklogPort
    for GitHubBacklogAdapter<E, R>
{
    fn scan_backlog<'a>(
        &'a self,
        repo: &'a str,
        backlog_issue_number: u64,
        corr: &'a CorrelationContext,
    ) -> BoxFuture<'a, Result<BacklogScanResult, AgentPortError>> {
        Box::pin(async move {
            let issue = self
                .gh
                .get_issue(repo, backlog_issue_number)
                .await
                .map_err(|e| AgentPortError::Backlog(e.to_string()))?;
            let body = issue.body.unwrap_or_default();

            let doc = match parse_backlog_document(&body, Some(repo)) {
                Ok(doc) => doc,
                Err(schema_err) => {
                    let mut fields = Map::new();
                    fields.insert("backlog_issue".to_string(), json!(backlog_issue_number));
                    fields.insert("reason_code".to_string(), json!(schema_err.reason_code()));
                    fields.insert("details".to_string(), json!(schema_err.details()));
                    self.telemetry.emit(LogRecord::new(
                        LogLevel::Error,
                        events::BACKLOG_SCHEMA_ERROR,
                        corr,
                        Utc::now(),
                        fields,
                    ));
                    return Ok(BacklogScanResult::SchemaError(schema_err));
                }
            };

            let mut resolver = PrerequisiteResolver::new(
                &self.gh,
                repo,
                backlog_issue_number,
                self.telemetry.as_ref(),
                corr.clone(),
            );
            let report = resolver
                .evaluate_backlog(&doc)
                .await
                .map_err(|e| AgentPortError::Backlog(e.to_string()))?;

            let active_owner_issues: BTreeSet<u64> = doc
                .rows
                .iter()
                .filter(|r| r.conwip_owner.is_some())
                .filter_map(fabrica_core::backlog::BacklogRow::parsed_issue_number)
                .collect();

            let eligible_items = report
                .eligible_issues
                .into_iter()
                .map(|issue_number| {
                    let subsystems = doc
                        .find_valid_row(issue_number)
                        .map_or_default(|(_, _, v)| v.subsystems.clone());
                    EligibleBacklogItem {
                        issue_number,
                        subsystems,
                    }
                })
                .collect();

            Ok(BacklogScanResult::Ready(BacklogScanSnapshot {
                active_owner_count: report.active_owner_count,
                active_owner_issues,
                eligible_items,
                malformed_row_count: report.malformed_row_count,
            }))
        })
    }

    fn apply_mutation<'a>(
        &'a self,
        repo: &'a str,
        backlog_issue_number: u64,
        config: &'a FabricaConfig,
        mutation: &'a BacklogMutation,
        corr: &'a CorrelationContext,
    ) -> BoxFuture<'a, Result<BacklogMutationStatus, AgentPortError>> {
        Box::pin(async move {
            let coordinator = BacklogCoordinator::with_runtime(
                &self.gh,
                repo,
                backlog_issue_number,
                self.default_branch.clone(),
                config.locks.clone(),
                self.holder.clone(),
                self.run_id.clone(),
                self.telemetry.as_ref(),
                self.metrics.as_ref(),
                corr.clone(),
                self.runtime.clone(),
            );
            let outcome = coordinator
                .apply_mutation(mutation)
                .await
                .map_err(|e| AgentPortError::Backlog(e.to_string()))?;
            Ok(map_mutation_outcome(outcome))
        })
    }
}
