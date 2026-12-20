use super::{
    EtagKey, GitHubTimelineReconciler, IssueRead, ReconcileIssueOutcome, ReconcilerError,
    merge_snapshot,
};
use chrono::{DateTime, Utc};
use fabrica_core::telemetry_api::{
    ConditionalResponse, GitHubPrSnapshot, GitHubTimelineClient, GitHubTimelineTarget,
    StoredGitHubTimelineEvent, TelemetryStore, TelemetryStoreError,
};
use fabrica_core::webhook::{TimelineChange, WebhookDelivery};
use std::collections::BTreeSet;

/// The caller owns receipt completion and scheduling of targeted REST reads.
#[derive(Debug, Default)]
pub struct WebhookProjection {
    pub issues: Vec<ReconcileIssueOutcome>,
    pub repairs: BTreeSet<GitHubTimelineTarget>,
}

impl<S: TelemetryStore + ?Sized, C: GitHubTimelineClient + ?Sized> GitHubTimelineReconciler<S, C> {
    /// Apply one authenticated receipt without contacting GitHub or advancing REST cursors.
    pub async fn project_webhook(
        &self,
        delivery: &WebhookDelivery,
        now: DateTime<Utc>,
    ) -> Result<WebhookProjection, ReconcilerError> {
        let receipt = &delivery.receipt;
        let hint = &receipt.wakeup;
        let repo = &hint.repo;
        let mut result = WebhookProjection::default();
        if !receipt.backlog && receipt.facts.is_empty() && !receipt.requires_refresh {
            return Ok(result);
        }
        let _guard = self.webhooks.lock_repo(repo).await;
        if receipt.backlog
            && self
                .config
                .backlog_label
                .trim()
                .eq_ignore_ascii_case(super::DEFAULT_BACKLOG_LABEL)
            && let Some(issue) = hint.issue
        {
            self.store.delete_issue_lifecycle(repo, issue.get()).await?;
            self.mark_backlog_issue_excluded(repo, issue.get(), true);
            return Ok(result);
        }
        if receipt.facts.is_empty() && !receipt.requires_refresh {
            return Ok(result);
        }
        let target = match (hint.issue, hint.pr) {
            (Some(n), None) => GitHubTimelineTarget::Issue(n.get()),
            (None, Some(n)) => GitHubTimelineTarget::Pr(n.get()),
            _ => {
                return Err(
                    TelemetryStoreError::Validation("ambiguous webhook thread".into()).into(),
                );
            }
        };
        if receipt.requires_refresh {
            result.repairs.insert(target);
        }
        let mut events = delivery.provisional_timeline_events();
        for fact in &receipt.facts {
            let Some(id) = fact.change.stable_id() else {
                continue;
            };
            match (&fact.change, target) {
                (TimelineChange::Reviewed { state, .. }, GitHubTimelineTarget::Pr(pr))
                    if fact.actor.is_some() =>
                {
                    events.push(StoredGitHubTimelineEvent {
                        repo: repo.clone(),
                        entity_type: "pr".into(),
                        entity_number: pr,
                        github_event_id: id,
                        event_type: "reviewed".into(),
                        actor: fact.actor.clone(),
                        label_name: None,
                        pr_number: Some(pr),
                        merge_commit_sha: None,
                        state_reason: Some(state.as_str().into()),
                        occurred_at: fact.occurred_at,
                    });
                }
                (
                    TimelineChange::Merged {
                        pr,
                        merge_commit_sha,
                    },
                    GitHubTimelineTarget::Pr(n),
                ) if pr.get() == n => {
                    // Retain the PR source even if the issue link arrives after this receipt.
                    events.push(merge_snapshot(
                        repo,
                        n,
                        fact.occurred_at,
                        fact.actor.clone(),
                        merge_commit_sha.clone(),
                    ));
                }
                _ => {
                    result.repairs.insert(target);
                }
            }
        }
        if events.is_empty() {
            return Ok(result);
        }
        let mut changes = crate::fleet::FleetChanges::default();
        if self.event_hub.is_some() {
            changes.watch(self.store.as_ref(), repo).await?;
        }
        self.store.upsert_github_timeline_events(&events).await?;
        if let Some(hub) = &self.event_hub {
            changes.publish(self.store.as_ref(), hub).await;
        }
        self.rebuild_target(repo, target, None, now, &mut result)
            .await?;
        Ok(result)
    }

    /// Refresh one original thread, including closed PRs outside the active poll.
    pub async fn repair_timeline(
        &self,
        repo: &str,
        target: GitHubTimelineTarget,
        now: DateTime<Utc>,
    ) -> Result<Vec<ReconcileIssueOutcome>, ReconcilerError> {
        let _guard = self.webhooks.lock_repo(repo).await;
        self.refresh_target(repo, target, now, false).await
    }

    pub(super) async fn refresh_target(
        &self,
        repo: &str,
        target: GitHubTimelineTarget,
        now: DateTime<Utc>,
        require_complete: bool,
    ) -> Result<Vec<ReconcileIssueOutcome>, ReconcilerError> {
        match target {
            GitHubTimelineTarget::Issue(issue) => {
                self.set_etag(EtagKey::IssueSnapshot(repo.into(), issue), None);
                self.set_etag(EtagKey::IssueTimeline(repo.into(), issue), None);
                let existing = self.store.get_issue_lifecycle(repo, issue).await?;
                let read = if require_complete {
                    IssueRead::Repair
                } else {
                    IssueRead::Poll(None)
                };
                Ok(self
                    .reconcile_issue_with_existing(repo, issue, read, existing.as_ref(), now)
                    .await?
                    .into_iter()
                    .collect())
            }
            GitHubTimelineTarget::Pr(pr) => {
                let snapshot = match self.client.fetch_pr_snapshot(repo, pr, None).await? {
                    ConditionalResponse::Modified { value, .. } => Some(value),
                    ConditionalResponse::NotModified if require_complete => {
                        return Err(super::drain::incomplete_refresh());
                    }
                    ConditionalResponse::NotModified => None,
                };
                self.set_etag(EtagKey::PrTimeline(repo.into(), pr), None);
                let (_, complete) = self.reconcile_escalation_pr(repo, pr, None).await?;
                if require_complete && !complete {
                    return Err(super::drain::incomplete_refresh());
                }
                if let Some(snap) = &snapshot
                    && let Some(merged_at) = snap.merged_at
                {
                    self.store
                        .upsert_github_timeline_events(&[merge_snapshot(
                            repo,
                            pr,
                            merged_at,
                            snap.merged_by.clone(),
                            snap.merge_commit_sha.clone(),
                        )])
                        .await?;
                }
                let mut result = WebhookProjection::default();
                self.rebuild_target(repo, target, snapshot.as_ref(), now, &mut result)
                    .await?;
                for other in result.repairs {
                    if other != target {
                        self.store.set_timeline_repair(repo, other, true).await?;
                    }
                }
                Ok(result.issues)
            }
        }
    }

    async fn rebuild_target(
        &self,
        repo: &str,
        target: GitHubTimelineTarget,
        snapshot: Option<&GitHubPrSnapshot>,
        now: DateTime<Utc>,
        result: &mut WebhookProjection,
    ) -> Result<(), ReconcilerError> {
        let candidates = match target {
            GitHubTimelineTarget::Issue(issue) => BTreeSet::from([issue]),
            GitHubTimelineTarget::Pr(pr) => self.store.list_pr_issue_candidates(repo, pr).await?,
        };
        if candidates.is_empty() {
            result.repairs.insert(target);
        }
        for issue in candidates {
            let existing = self.store.get_issue_lifecycle(repo, issue).await?;
            if let Some(outcome) = self
                .reconcile_issue_with_existing(
                    repo,
                    issue,
                    IssueRead::Project(target, snapshot),
                    existing.as_ref(),
                    now,
                )
                .await?
            {
                result.issues.push(outcome);
            } else if !self.is_excluded_backlog_issue(repo, issue) {
                result.repairs.insert(target);
                result.repairs.insert(GitHubTimelineTarget::Issue(issue));
            }
        }
        Ok(())
    }
}
