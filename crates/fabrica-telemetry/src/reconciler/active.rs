use super::{
    EtagKey, GitHubTimelineReconciler, IssueRead, LIST_PAGE_SIZE, MAX_LINKAGE_RETRIES_PER_PASS,
    ReconcilePassSummary, ReconcilerError, is_pass_abort_error,
};
use crate::lifecycle_queries::for_each_issue_lifecycle;
use chrono::{DateTime, Utc};
use fabrica_core::telemetry_api::{
    ConditionalResponse, GitHubTimelineClient, GitHubTimelineTarget, IssueLifecycleStatus,
    IssueLifecycleSummary, IssuesQuery, StoredGitHubTimelineEvent, TelemetryStore, TimeRangeQuery,
};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

impl<S: TelemetryStore + ?Sized, C: GitHubTimelineClient + ?Sized> GitHubTimelineReconciler<S, C> {
    fn count_linkage_retry(&self, repo: &str, issue_number: u64) {
        let mut retries = self
            .linkage_retries
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(pending) = retries.get_mut(repo)
            && let Some(remaining) = pending.get_mut(&issue_number)
        {
            *remaining -= 1;
            if *remaining == 0 {
                pending.remove(&issue_number);
                (self.diagnostic_sink)(json!({
                    "event":"telemetry.linkage_retries_exhausted", "level":"warn",
                    "repo":self.redactor.redact(repo), "issue":issue_number,
                }));
            }
        }
    }

    /// Reconciles all active, escalated, and `awaiting_human_merge` issues for `repo`
    /// plus original escalation threads and bounded terminal PR linkage retries.
    pub async fn reconcile_active_issues(
        &self,
        repo: &str,
        now: DateTime<Utc>,
    ) -> Result<ReconcilePassSummary, ReconcilerError> {
        let _guard = self.webhooks.lock_repo(repo).await;
        self.active_pass(repo, now).await
    }

    pub(super) async fn active_pass(
        &self,
        repo: &str,
        now: DateTime<Utc>,
    ) -> Result<ReconcilePassSummary, ReconcilerError> {
        let query = IssuesQuery {
            range: TimeRangeQuery {
                repo: Some(repo.to_owned()),
                ..TimeRangeQuery::default()
            },
            ..IssuesQuery::default()
        };
        let mut target_issues = BTreeMap::new();
        let mut excluded_participant_issues = BTreeSet::new();
        for participant in self
            .store
            .list_issue_participants(&query.range, None)
            .await?
        {
            if self.is_excluded_backlog_issue(repo, participant.issue_number) {
                excluded_participant_issues.insert(participant.issue_number);
            } else {
                target_issues.insert(participant.issue_number, None);
            }
        }

        let mut target_prs = BTreeSet::new();
        for trigger in crate::escalations::list_triggers(self.store.as_ref(), Some(repo)).await? {
            let Some(pr) = trigger.record.pr_number.filter(|n| *n > 0) else {
                continue;
            };
            target_prs.insert(pr);
            if let Some(issue) = trigger.record.issue_number.filter(|n| *n > 0)
                && !self.is_excluded_backlog_issue(repo, issue)
            {
                target_issues.insert(issue, None);
            }
        }

        // Resolve tentative targets before any writes or GitHub calls. Only keep
        // full rows for work that still needs polling, not all terminal history.
        let pending = self
            .linkage_retries
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(repo)
            .cloned()
            .unwrap_or_default();
        let mut terminal_retries = BTreeSet::new();
        let mut terminal_links = BTreeMap::new();
        for_each_issue_lifecycle(self.store.as_ref(), &query, LIST_PAGE_SIZE, |lc| {
            excluded_participant_issues.remove(&lc.issue_number);
            if is_terminal(&lc) {
                if let Some(pr) = lc.pr_number.filter(|pr| target_prs.contains(pr)) {
                    terminal_links.insert(lc.issue_number, pr);
                }
                if terminal_retries.len() >= MAX_LINKAGE_RETRIES_PER_PASS
                    || !pending.contains_key(&lc.issue_number)
                {
                    target_issues.remove(&lc.issue_number);
                    return;
                }
                terminal_retries.insert(lc.issue_number);
            }
            target_issues.insert(lc.issue_number, Some(lc));
        })
        .await?;

        let mut summary = ReconcilePassSummary {
            repo: repo.to_string(),
            ..ReconcilePassSummary::default()
        };

        for issue_number in excluded_participant_issues {
            if let Err(err) = self.store.delete_issue_lifecycle(repo, issue_number).await {
                let reconciler_err = ReconcilerError::Store(err);
                summary.failed_issues += 1;
                self.log_reconcile_error("active_issue", repo, Some(issue_number), &reconciler_err);
            }
        }

        // Refresh PR evidence before materializing issues that join these timelines.
        self.reconcile_escalation_prs(repo, target_prs, &terminal_links, &mut summary)
            .await?;
        // A PR write can commit before a pass aborts or a lifecycle write fails.
        // Keep those PRs pending even if the next poll gets a 304 or skips a merge.
        let mut refreshed = self
            .pending_pr_refreshes
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(repo)
            .cloned()
            .unwrap_or_default();
        let keys: Vec<_> = terminal_links
            .iter()
            .filter(|(issue, pr)| refreshed.contains(pr) && !target_issues.contains_key(issue))
            .map(|(&issue, _)| (repo.to_owned(), issue))
            .collect();
        if !keys.is_empty() {
            for ((_, issue), lc) in self.store.get_issue_lifecycles_batch(&keys).await? {
                if is_terminal(&lc) && lc.pr_number.as_ref() == terminal_links.get(&issue) {
                    target_issues.insert(issue, Some(lc));
                }
            }
        }
        for (issue_number, existing) in target_issues {
            let read = if terminal_links.contains_key(&issue_number)
                && !terminal_retries.contains(&issue_number)
            {
                IssueRead::Stored
            } else {
                IssueRead::Poll(None)
            };
            match self
                .reconcile_issue_with_existing(repo, issue_number, read, existing.as_ref(), now)
                .await
            {
                Ok(Some(outcome)) => {
                    summary.issues_reconciled += 1;
                    summary.inserted_github_events += outcome.inserted_github_events;
                    summary.emitted_reconciled_events += outcome.emitted_reconciled_events.len();
                }
                Ok(None) => {}
                Err(err) if is_pass_abort_error(&err) => {
                    return Err(err);
                }
                Err(err) => {
                    if let Some(pr) = terminal_links.get(&issue_number) {
                        refreshed.remove(pr);
                    }
                    summary.failed_issues += 1;
                    self.log_reconcile_error("active_issue", repo, Some(issue_number), &err);
                }
            }
            if terminal_retries.contains(&issue_number) {
                self.count_linkage_retry(repo, issue_number);
            }
        }

        if let Some(pending) = self
            .pending_pr_refreshes
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_mut(repo)
        {
            pending.retain(|pr| !refreshed.contains(pr));
        }
        Ok(summary)
    }

    async fn reconcile_escalation_prs(
        &self,
        repo: &str,
        mut target_prs: BTreeSet<u64>,
        terminal_links: &BTreeMap<u64, u64>,
        summary: &mut ReconcilePassSummary,
    ) -> Result<(), ReconcilerError> {
        // A closed PR can reopen. Only a recorded PR timeline merge is terminal.
        let numbers: Vec<_> = target_prs.iter().copied().collect();
        let mut previous: HashMap<_, _> = terminal_links
            .values()
            .map(|&pr| (pr, HashMap::new()))
            .collect();
        for event in self.store.list_github_work_events(repo, &numbers).await? {
            if event.entity_type != "pr" {
                continue;
            }
            if event.event_type == "merged" && !event.github_event_id.starts_with("snapshot:") {
                target_prs.remove(&event.entity_number);
            } else if let Some(facts) = previous.get_mut(&event.entity_number)
                && let Some(fact) = pr_lifecycle_fact(&event)
            {
                facts.insert(event.github_event_id, fact);
            }
        }
        for pr in target_prs {
            match self
                .reconcile_escalation_pr(repo, pr, previous.get(&pr))
                .await
            {
                Ok((count, _)) => summary.inserted_github_events += count,
                Err(err) if is_pass_abort_error(&err) => return Err(err),
                Err(err) => {
                    summary.failed_issues += 1;
                    self.log_reconcile_error("escalation_pr", repo, Some(pr), &err);
                }
            }
        }

        Ok(())
    }

    pub(super) async fn reconcile_escalation_pr(
        &self,
        repo: &str,
        pr: u64,
        previous: Option<&HashMap<String, PrLifecycleFact>>,
    ) -> Result<(usize, bool), ReconcilerError> {
        let key = EtagKey::PrTimeline(repo.to_owned(), pr);
        let ConditionalResponse::Modified { mut value, etag } = self
            .read_timeline(repo, GitHubTimelineTarget::Pr(pr), &key)
            .await?
        else {
            return Ok((0, false));
        };
        let complete = value.coverage.is_some() && !value.incomplete_linkage;
        value.events.retain(|event| {
            event.is_transition() || matches!(event.event_type.as_str(), "merged" | "reviewed")
        });
        let mut inserted = 0;
        if !value.events.is_empty() || value.coverage.is_some() {
            let mut changes = crate::fleet::FleetChanges::default();
            if self.event_hub.is_some() {
                changes.watch(self.store.as_ref(), repo).await?;
            }
            // Coverage can remove a blocker even when no native rows changed.
            let refresh = previous.is_some_and(|facts| {
                if value.coverage.as_ref().is_some_and(|coverage| {
                    facts.iter().any(|(id, fact)| {
                        id.starts_with(fabrica_core::webhook::PROVISIONAL_TIMELINE_PREFIX)
                            && matches!(fact, PrLifecycleFact::Blocker(at, ..) if *at < coverage.before)
                    })
                }) {
                    return true;
                }
                let mut seen = HashSet::new();
                value.events.iter().rev().any(|event| {
                    event.entity_type == "pr"
                        && event.entity_number == pr
                        && seen.insert(&event.github_event_id)
                        && facts.get(&event.github_event_id).copied() != pr_lifecycle_fact(event)
                })
            });
            inserted = self.store.apply_github_timeline(value).await?;
            if refresh {
                self.pending_pr_refreshes
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .entry(repo.to_owned())
                    .or_default()
                    .insert(pr);
            }
            if let Some(hub) = &self.event_hub {
                changes.publish(self.store.as_ref(), hub).await;
            }
        }
        self.set_etag(key, etag);
        Ok((inserted, complete))
    }
}

fn is_terminal(lc: &IssueLifecycleSummary) -> bool {
    lc.status == IssueLifecycleStatus::Closed
        || (lc.status == IssueLifecycleStatus::Merged && lc.closed_at.is_some())
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum PrLifecycleFact {
    Blocker(DateTime<Utc>, &'static str, bool),
    Merge(DateTime<Utc>),
}

fn pr_lifecycle_fact(event: &StoredGitHubTimelineEvent) -> Option<PrLifecycleFact> {
    match event.event_type.as_str() {
        "labeled" | "unlabeled" => Some(PrLifecycleFact::Blocker(
            event.occurred_at,
            fabrica_core::escalations::blocker(event.label_name.as_deref()?)?,
            event.event_type == "labeled",
        )),
        "merged" => Some(PrLifecycleFact::Merge(event.occurred_at)),
        _ => None,
    }
}
