use super::lifecycle::issue_topology;
use super::{
    GitHubTimelineReconciler, IssueEvidence, materialize_issue_projection, runner_replay_order,
};
use crate::ingestion::workflow_run_projection;
use crate::issues::stored_issue_breakdown;
use chrono::{DateTime, Utc};
use fabrica_core::telemetry_api::{
    GitHubTimelineClient, IssueLifecycleSummary, TelemetryStore, TelemetryStoreError,
    TimelinePhaseBreakdown, TopologyBackfillUnit, TopologyEventUnit, TopologyWrite,
};

fn repair_rework(summary: &mut IssueLifecycleSummary, phases: &TimelinePhaseBreakdown) {
    if !summary.needs_rework_backfill() {
        return;
    }
    // Partial retention can leave a nonzero split that no longer fits the stored partition.
    if phases.rework_ms != summary.rework_ms
        || phases.rework_active_agent_execution_ms > summary.active_agent_execution_ms
        || phases.rework_remote_ci_wait_ms > summary.remote_ci_wait_ms
        || phases.rework_peer_review_queue_wait_ms > summary.peer_review_queue_wait_ms
    {
        summary.rework_unavailable = true;
        return;
    }
    summary.rework_active_agent_execution_ms = phases.rework_active_agent_execution_ms;
    summary.rework_remote_ci_wait_ms = phases.rework_remote_ci_wait_ms;
    summary.rework_peer_review_queue_wait_ms = phases.rework_peer_review_queue_wait_ms;
}

impl<S: TelemetryStore + ?Sized, C: GitHubTimelineClient + ?Sized> GitHubTimelineReconciler<S, C> {
    /// Replay one pending page from local evidence only. Resume after the returned
    /// key next tick, wrapping to retry failures once the scan reaches the end.
    pub async fn backfill_topology(
        &self,
        now: DateTime<Utc>,
        after: Option<&TopologyBackfillUnit>,
    ) -> Result<Option<TopologyBackfillUnit>, TelemetryStoreError> {
        let limit = self.config.topology_backfill_limit;
        if limit == 0 {
            return Ok(None);
        }
        let repos = self.config.allowlist();
        let mut units = self
            .store
            .topology_backfill_batch(&repos, after, limit.saturating_add(1))
            .await?;
        let more = units.len() > limit;
        units.truncate(limit);
        for unit in &units {
            if let Err(err) = self.backfill_unit(unit, now).await {
                self.log_reconcile_error(
                    "topology_backfill",
                    &unit.repo,
                    unit.issue_number,
                    &err.into(),
                );
            }
        }
        Ok(if more { units.pop() } else { None })
    }

    async fn backfill_unit(
        &self,
        unit: &TopologyBackfillUnit,
        now: DateTime<Utc>,
    ) -> Result<(), TelemetryStoreError> {
        let repo = &unit.repo;
        let key = &unit.unit_key;
        let Some(number) = unit.issue_number else {
            let history = self
                .store
                .get_workflow_run_events(repo, &unit.workflow, key)
                .await?;
            let projection = workflow_run_projection(repo, &unit.workflow, key, history);
            self.store
                .write_unit_topology_projection(&projection, None, TopologyWrite::Backfill(None))
                .await?;
            return Ok(());
        };

        let _guard = self.webhooks.lock_repo(repo).await;
        let previous = self.store.get_issue_lifecycle(repo, number).await?;
        // A superseded trace may still have pending rows, but must not take
        // ownership of the current issue's lifecycle.
        let current = previous
            .as_ref()
            .filter(|lc| lc.issue_trace_id == *key && lc.workflow == unit.workflow);
        if unit.rework_only && !current.is_some_and(IssueLifecycleSummary::needs_rework_backfill) {
            return Ok(());
        }
        let mut runner: Vec<_> = self
            .store
            .get_issue_events(repo, key)
            .await?
            .into_iter()
            .map(|event| event.record)
            .filter(|record| {
                record.workflow == unit.workflow
                    && record.issue_number.is_none_or(|n| n == number)
                    && TopologyEventUnit::from_record(record)
                        .is_none_or(|u| u.workflow_run_id().is_none())
            })
            .collect();
        let github = self.store.get_issue_github_timeline(repo, number).await?;
        let (mut summary, mut projection) = if let Some(lc) = current {
            runner.sort_by(runner_replay_order);
            let tracked = !runner.is_empty();
            let mut breakdown = stored_issue_breakdown(lc, runner, github, now);
            let mut summary = lc.clone();
            repair_rework(&mut summary, &breakdown);
            if !unit.rework_only {
                summary.has_runner_telemetry = tracked;
                summary.pre_claim_human_wait_ms = breakdown.pre_claim_human_wait_ms;
                summary.first_pass_ms = breakdown.first_pass_ms;
                summary.backward_loop_ms = breakdown.backward_loop_ms;
                summary.intra_phase_loop_ms = breakdown.intra_phase_loop_ms;
                summary.backward_loop_cycles = breakdown.backward_loop_cycles;
                summary.intra_phase_loop_cycles = breakdown.intra_phase_loop_cycles;
                summary.loop_breakdown = std::mem::take(&mut breakdown.loop_breakdown);
            }
            let projection = issue_topology(&summary, breakdown);
            (summary, projection)
        } else {
            materialize_issue_projection(
                repo,
                number,
                key,
                IssueEvidence {
                    runner_events: &runner,
                    github_events: &github,
                    ..Default::default()
                },
                now,
            )
        };
        projection.workflow.clone_from(&unit.workflow);
        summary.workflow.clone_from(&unit.workflow);
        let lifecycle = (previous.is_none() || current.is_some()).then_some(&summary);
        let mode = match previous {
            Some(lc) if unit.rework_only => TopologyWrite::ReworkOnly(Box::new(lc)),
            other => TopologyWrite::Backfill(other.map(Box::new)),
        };
        let applied = self
            .store
            .write_unit_topology_projection(&projection, lifecycle, mode)
            .await?;
        if applied
            && lifecycle.is_some()
            && let Some(hub) = &self.event_hub
        {
            hub.publish_lifecycle_updated(None, summary);
        }
        Ok(())
    }
}
