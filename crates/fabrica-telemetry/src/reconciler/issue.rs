use super::lifecycle::{compute_active_labels, resolve_pr_link};
use super::milestones::{
    build_human_merge_reconciled_events, issue_snapshot_events, merge_snapshot,
};
use super::{
    EtagKey, GitHubTimelineReconciler, IssueEvidence, IssueRead, ReconcileIssueOutcome,
    ReconcilerError, drain, materialize_issue_projection, runner_replay_order,
};
use chrono::{DateTime, Utc};
use fabrica_core::telemetry::{LogRecord, compute_issue_trace_id};
use fabrica_core::telemetry_api::{
    ConditionalResponse, GitHubIssueSnapshot, GitHubTimelineBatch, GitHubTimelineClient,
    GitHubTimelineTarget, IssueLifecycleSummary, StoredTelemetryEvent, TelemetryStore,
};
use std::collections::HashMap;

impl<S: TelemetryStore + ?Sized, C: GitHubTimelineClient + ?Sized> GitHubTimelineReconciler<S, C> {
    /// Reconciles a single `(repo, issue_number)` against GitHub's timeline and issue/PR
    /// snapshots, deduplicates milestones into `github_timeline_events`, emits synthetic
    /// `pr.merged_reconciled` / `issue.completed_reconciled` events when a human merges a
    /// `pr.handoff_human_merge` PR, and atomically replaces the issue lifecycle and topology.
    ///
    /// Returns `Ok(None)` without materializing `issue_lifecycles` (and purges any
    /// pre-existing `issue_lifecycles` and `issue_participants` rows) when the issue
    /// carries the configured central Backlog Issue label (`config.backlog_label`,
    /// default `fabrica:backlog`).
    pub async fn reconcile_issue(
        &self,
        repo: &str,
        issue_number: u64,
        prefetched_snapshot: Option<&GitHubIssueSnapshot>,
        now: DateTime<Utc>,
    ) -> Result<Option<ReconcileIssueOutcome>, ReconcilerError> {
        let _guard = self.webhooks.lock_repo(repo).await;
        let existing = self.store.get_issue_lifecycle(repo, issue_number).await?;
        self.reconcile_issue_with_existing(
            repo,
            issue_number,
            IssueRead::Poll(prefetched_snapshot),
            existing.as_ref(),
            now,
        )
        .await
    }

    pub(super) async fn reconcile_issue_with_existing(
        &self,
        repo: &str,
        issue_number: u64,
        read: IssueRead<'_>,
        existing: Option<&IssueLifecycleSummary>,
        now: DateTime<Utc>,
    ) -> Result<Option<ReconcileIssueOutcome>, ReconcilerError> {
        let mut changes = crate::fleet::FleetChanges::default();
        // A subscriber may connect while the GitHub requests are in flight.
        if self.event_hub.is_some() {
            changes.watch(self.store.as_ref(), repo).await?;
        }
        let result = self
            .reconcile_and_store(repo, issue_number, read, existing, now, &mut changes)
            .await;
        // Timeline writes can commit even if a subsequent GitHub fetch fails.
        if let Some(hub) = &self.event_hub {
            changes.publish(self.store.as_ref(), hub).await;
        }
        result
    }

    async fn reconcile_and_store(
        &self,
        repo: &str,
        issue_number: u64,
        read: IssueRead<'_>,
        existing: Option<&IssueLifecycleSummary>,
        now: DateTime<Utc>,
        changes: &mut crate::fleet::FleetChanges,
    ) -> Result<Option<ReconcileIssueOutcome>, ReconcilerError> {
        let mut batch = GitHubTimelineBatch::default();
        let mut pending_etags: Vec<(EtagKey, Option<String>)> = Vec::new();

        // 1. Authoritative issue snapshot
        let fetched_snapshot = match read {
            IssueRead::Stored | IssueRead::Project(..) => None,
            IssueRead::Poll(Some(snap)) => Some(snap.clone()),
            IssueRead::Poll(None) | IssueRead::Repair => {
                let key = EtagKey::IssueSnapshot(repo.to_string(), issue_number);
                let etag = self.get_etag(&key);
                match self
                    .client
                    .fetch_issue_snapshot(repo, issue_number, etag.as_deref())
                    .await?
                {
                    ConditionalResponse::NotModified if matches!(read, IssueRead::Repair) => {
                        return Err(drain::incomplete_refresh());
                    }
                    ConditionalResponse::NotModified => None,
                    ConditionalResponse::Modified { value, etag } => {
                        pending_etags.push((key, etag));
                        Some(value)
                    }
                }
            }
        };

        let backlog = fetched_snapshot.as_ref().map_or_else(
            || self.is_excluded_backlog_issue(repo, issue_number),
            |snap| self.is_backlog_issue_snapshot(snap),
        );
        if backlog {
            self.store
                .delete_issue_lifecycle(repo, issue_number)
                .await?;
            self.mark_backlog_issue_excluded(repo, issue_number, true);
            // A transition may have been projected before the Backlog label was known.
            if !matches!(read, IssueRead::Repair)
                || !self
                    .store
                    .pending_timeline_repairs(repo)
                    .await?
                    .contains(&GitHubTimelineTarget::Issue(issue_number))
            {
                for (key, etag) in pending_etags {
                    self.set_etag(key, etag);
                }
                return Ok(None);
            }
        } else if let Some(snap) = fetched_snapshot.as_ref() {
            self.mark_backlog_issue_excluded(repo, issue_number, false);
            batch.events = issue_snapshot_events(repo, issue_number, snap);
        }

        // 2. Issue timeline events (labels, cross-references, close/reopen)
        let tl_key = EtagKey::IssueTimeline(repo.to_string(), issue_number);
        let mut incomplete_linkage = None;
        if matches!(read, IssueRead::Poll(_) | IssueRead::Repair)
            && let ConditionalResponse::Modified { value, etag } = self
                .read_timeline(repo, GitHubTimelineTarget::Issue(issue_number), &tl_key)
                .await?
        {
            incomplete_linkage = Some(value.incomplete_linkage);
            pending_etags.push((tl_key, etag));
            batch.events.extend(value.events);
            batch.coverage = value.coverage;
            batch.legacy_links = value.legacy_links;
            batch.incomplete_linkage = value.incomplete_linkage;
        }

        let coverage = batch.coverage.as_ref().map(|c| c.before);
        if matches!(read, IssueRead::Repair) && (coverage.is_none() || batch.incomplete_linkage) {
            return Err(drain::incomplete_refresh());
        }
        let mut inserted_github_events = if batch.events.is_empty() && batch.coverage.is_none() {
            0
        } else {
            self.store.apply_github_timeline(batch).await?
        };
        if backlog {
            return Ok(None);
        }

        // 3. Load runner events + stored GitHub timeline events to determine linked PR
        let issue_trace_id = existing.map_or_else(
            || compute_issue_trace_id(repo, issue_number),
            |lc| lc.issue_trace_id.clone(),
        );
        let mut runner_events: Vec<LogRecord> = self
            .store
            .get_issue_events(repo, &issue_trace_id)
            .await?
            .into_iter()
            .map(|e| e.record)
            .collect();
        let mut github_events = self
            .store
            .get_issue_github_timeline(repo, issue_number)
            .await?;

        runner_events.sort_by(runner_replay_order);
        let (candidate, ambiguous_link) = resolve_pr_link(&runner_events, &github_events);
        // The lifecycle keeps polling's tie-break, but it cannot authorize a PR join.
        let pr_number = candidate.filter(|_| !ambiguous_link);
        if let IssueRead::Project(target, _) = read {
            if ambiguous_link
                || matches!(target, GitHubTimelineTarget::Pr(pr) if pr_number != Some(pr))
            {
                return Ok(None);
            }
            let backlog = self.config.backlog_label.trim().to_ascii_lowercase();
            if !backlog.is_empty() && compute_active_labels(None, &github_events).contains(&backlog)
            {
                self.store
                    .delete_issue_lifecycle(repo, issue_number)
                    .await?;
                self.mark_backlog_issue_excluded(repo, issue_number, true);
                return Ok(None);
            }
        }
        if matches!(read, IssueRead::Stored) && existing.and_then(|lc| lc.pr_number) != pr_number {
            return Ok(None);
        }

        // 4. Fetch linked PR snapshot for authoritative merged_at / merged_by / merge_commit_sha
        let mut pr_snapshot = match read {
            IssueRead::Project(_, snapshot) => snapshot.cloned(),
            _ => None,
        };
        if matches!(read, IssueRead::Poll(_) | IssueRead::Repair)
            && let Some(pr_num) = pr_number
        {
            // A 304 reuses this issue's lifecycle, not another issue's view of the PR.
            let pr_key = EtagKey::PrSnapshot {
                repo: repo.to_string(),
                issue: issue_number,
                pr: pr_num,
            };
            let pr_etag = existing
                .filter(|_| !matches!(read, IssueRead::Repair))
                .filter(|lc| lc.pr_number == Some(pr_num) && lc.pr_opened_at.is_some())
                .and_then(|_| self.get_etag(&pr_key));
            if let ConditionalResponse::Modified { value, etag } = self
                .client
                .fetch_pr_snapshot(repo, pr_num, pr_etag.as_deref())
                .await?
            {
                pending_etags.push((pr_key, etag));
                pr_snapshot = Some(value);
            } else if matches!(read, IssueRead::Repair) {
                return Err(drain::incomplete_refresh());
            }
        }

        // The timeline join still uses the previous lifecycle's PR until step 7.
        let mut merge = pr_snapshot.as_ref().and_then(|pr| {
            Some(merge_snapshot(
                repo,
                pr.number,
                pr.merged_at?,
                pr.merged_by.clone(),
                pr.merge_commit_sha.clone(),
            ))
        });
        if existing.and_then(|lc| lc.pr_number) != pr_number
            || matches!(read, IssueRead::Project(..))
        {
            github_events.retain(|ev| ev.entity_type != "pr");
            if let Some(pr_num) = pr_number {
                let id = format!("snapshot:pr:{pr_num}:merged");
                let has_snapshot = github_events.iter().any(|ev| ev.github_event_id == id);
                for event in self.store.list_github_work_events(repo, &[pr_num]).await? {
                    if event.entity_type != "pr" || event.entity_number != pr_num {
                        continue;
                    }
                    if event.github_event_id == id {
                        if !has_snapshot && pr_snapshot.is_none() {
                            merge = Some(event);
                        }
                    } else {
                        github_events.push(event);
                    }
                }
            }
        }
        if let Some(mut event) = merge {
            event.entity_type = "issue".into();
            event.entity_number = issue_number;
            inserted_github_events += self
                .store
                .upsert_github_timeline_events(std::slice::from_ref(&event))
                .await?;
            github_events
                .retain(|e| e.entity_type != "issue" || e.github_event_id != event.github_event_id);
            github_events.push(event);
        }

        // 5. Derive the lifecycle and topology from the same timeline decomposition.
        let materialize = |records: &[LogRecord]| {
            materialize_issue_projection(
                repo,
                issue_number,
                &issue_trace_id,
                IssueEvidence {
                    runner_events: records,
                    github_events: &github_events,
                    issue_snapshot: fetched_snapshot.as_ref(),
                    pr_snapshot: pr_snapshot.as_ref(),
                    existing,
                    coverage_before: coverage,
                },
                now,
            )
        };
        let (mut lifecycle, mut topology) = materialize(&runner_events);

        // 6. Emit synthetic reconciled milestones for Stage 6 human-merge close-out
        // An earlier, unambiguous read may already have cached a merge.
        let synthetic = if ambiguous_link {
            Vec::new()
        } else {
            build_human_merge_reconciled_events(
                &self.config.reconciler_agent,
                &lifecycle,
                &runner_events,
                &github_events,
            )
        };

        let mut emitted_reconciled_events = Vec::new();
        let mut max_synthetic_seq: Option<i64> = None;
        if !synthetic.is_empty() {
            let outcome = self.store.ingest_events(&synthetic).await?;
            let seq_by_id: HashMap<&str, i64> = outcome
                .accepted_event_seqs
                .iter()
                .map(|(id, seq)| (id.as_str(), *seq))
                .collect();
            for ev in synthetic {
                if outcome.accepted_event_ids.contains(&ev.event_id) {
                    emitted_reconciled_events.push(ev.event.clone());
                    if let Some(&seq) = seq_by_id.get(ev.event_id.as_str()) {
                        max_synthetic_seq = Some(max_synthetic_seq.map_or(seq, |m| m.max(seq)));
                        changes.advance(repo, seq);
                        if let Some(ref hub) = self.event_hub {
                            hub.publish_telemetry_event(StoredTelemetryEvent {
                                seq,
                                record: ev.clone(),
                            });
                        }
                    }
                    runner_events.push(ev);
                }
            }
            // Include newly persisted merge milestones just as a subsequent replay would.
            if !emitted_reconciled_events.is_empty() {
                (lifecycle, topology) = materialize(&runner_events);
            }
        }

        // 7. Even unchanged totals can hide revised visits or an empty projection.
        // Commit both before publishing the lifecycle or advancing validators.
        self.store
            .replace_unit_topology_projection(&topology, Some(&lifecycle))
            .await?;
        if matches!(read, IssueRead::Stored) && existing == Some(&lifecycle) {
            return Ok(None);
        }
        if let Some(incomplete) = incomplete_linkage {
            self.set_incomplete_linkage(repo, issue_number, incomplete);
        }

        if let Some(ref hub) = self.event_hub {
            hub.publish_lifecycle_updated(max_synthetic_seq, lifecycle.clone());
        }

        for (key, etag) in pending_etags {
            self.set_etag(key, etag);
        }

        Ok(Some(ReconcileIssueOutcome {
            lifecycle,
            inserted_github_events,
            emitted_reconciled_events,
        }))
    }
}
