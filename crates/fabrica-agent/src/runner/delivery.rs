//! Feature delivery owns the transitions between foreground cycles (ADR 0028).

use super::wakeup::{Poll, PollWait};
use super::{AgentError, AgentRunSummary, CycleOutcome, IssueAgentRunner};
use fabrica_core::agent::{AgentPortError, DeferralEvidence, EligibleBacklogItem, GitHubAgentPort};
use fabrica_core::config::EffectiveConflictPolicy;
use fabrica_core::telemetry::RunnerState;
use std::time::Duration;

mod checkpoint;
mod ejection;
mod pending;
mod recovery;
pub use crate::stage6_7::VerifiedCompletion;
pub use checkpoint::{DeliverySnapshot, DeliveryWrite};
pub use ejection::{QueueCause, QueueEjection, QueueFailure};
pub(super) use pending::Pending;
pub use recovery::Continuation;

/// Read-side metadata only; the workflow never dispatches by telemetry ID.
pub use fabrica_core::topology::feature_delivery_topology_descriptor as descriptor;

#[derive(Debug)]
pub enum Mode {
    Once,
    Continuous,
    UntilMainUpdate { baseline_sha: Option<String> },
}

/// Call before taking the lease, only after mandatory eligibility reads succeed.
/// `None` keeps human priority. Errors abandon the preference; any rate-limit
/// delay has already been observed, without retrying the optional read.
pub async fn check_deferral(
    github: &dyn GitHubAgentPort,
    repo: &str,
    policy: EffectiveConflictPolicy,
    eligible: &[EligibleBacklogItem],
    winner: u64,
) -> Result<Option<DeferralEvidence>, AgentPortError> {
    let Some(skipped) = DeferralEvidence::skipped(policy, eligible, winner) else {
        return Ok(None);
    };
    let result = tokio::time::timeout(Duration::from_secs(15), async {
        let mut readings = Vec::with_capacity(skipped.len());
        for row in skipped {
            let Some(reading) = github.deferral_triage(repo, row.issue_number).await? else {
                return Ok(None);
            };
            if !reading.within_limit(policy) {
                return Ok(None);
            }
            readings.push((row.issue_number, reading));
        }
        Ok(DeferralEvidence::verify(
            repo, policy, eligible, winner, &readings,
        ))
    })
    .await
    .map_err(|_| AgentPortError::GitHub("deferral triage lookup timed out after 15s".into()))?;
    // The lookup deadline must not truncate GitHub's Retry-After.
    if let Err(AgentPortError::GitHubBackoff(delay)) = &result {
        tokio::time::sleep(*delay).await;
    }
    result
}

/// Run one foreground cycle or reselect from GitHub until shutdown or a safe update exit.
pub async fn run(
    runner: &mut IssueAgentRunner,
    mut mode: Mode,
) -> Result<AgentRunSummary, AgentError> {
    match &mut mode {
        Mode::Once => {
            return Ok(AgentRunSummary {
                cycles_executed: 1,
                last_outcome: runner.run_cycle(Poll::Once).await?,
            });
        }
        Mode::Continuous => {}
        Mode::UntilMainUpdate { baseline_sha } => {
            *baseline_sha = baseline_sha
                .take()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            if baseline_sha.is_none() {
                check_update(runner, baseline_sha);
            }
        }
    }

    let mut cycles_executed = 0u64;
    let mut wait = PollWait::default();
    let mut poll = Poll::Scheduled;
    let last_outcome = loop {
        if runner.ports.runtime.is_shutdown() {
            break CycleOutcome::Shutdown;
        }
        let outcome = runner.run_cycle(poll).await?;
        cycles_executed = cycles_executed.saturating_add(1);

        // Waiting on one PR, retrying later or handing off does not idle the whole agent.
        let idle = match outcome {
            CycleOutcome::Shutdown | CycleOutcome::UpdateAvailable { .. } => break outcome,
            CycleOutcome::Idle => true,
            CycleOutcome::DecompositionProposed { .. }
            | CycleOutcome::DecompositionMaterialized { .. }
            | CycleOutcome::ReadinessBounced { .. }
            | CycleOutcome::PrOpened { .. }
            | CycleOutcome::PeerReviewSubmitted { .. }
            | CycleOutcome::PeerReviewDiscardedStale { .. }
            | CycleOutcome::PeerReviewFailed { .. }
            | CycleOutcome::PrAwaitingReview { .. }
            | CycleOutcome::HandedOffForHumanMerge { .. }
            | CycleOutcome::PrMergedAndCompleted { .. }
            | CycleOutcome::Escalated { .. } => false,
        };
        if let Mode::UntilMainUpdate { baseline_sha } = &mut mode
            && let Some(update) = check_update(runner, baseline_sha)
        {
            break update;
        }
        poll = if idle {
            let Some(next) = runner.wait_for_poll_or_shutdown(&mut wait).await else {
                break CycleOutcome::Shutdown;
            };
            next
        } else {
            wait.reselect()
        };
    };
    runner.set_heartbeat_state(RunnerState::Draining);
    Ok(AgentRunSummary {
        cycles_executed,
        last_outcome,
    })
}

fn check_update(runner: &IssueAgentRunner, baseline: &mut Option<String>) -> Option<CycleOutcome> {
    // A transient fetch failure defers the check to the next safe boundary.
    let remote = runner.ports.git.fetch_origin_main_sha().ok()??;
    let remote = remote.trim();
    if remote.is_empty() {
        return None;
    }
    let baseline = baseline.get_or_insert_with(|| remote.to_string());
    let restart_pending = !shas_match(baseline, remote);
    runner.heartbeat.observe_update(remote, restart_pending);
    restart_pending.then(|| CycleOutcome::UpdateAvailable {
        baseline_sha: baseline.clone(),
        remote_sha: remote.to_string(),
    })
}

fn shas_match(a: &str, b: &str) -> bool {
    let a = a.trim().to_ascii_lowercase();
    let b = b.trim().to_ascii_lowercase();
    if a.is_empty() || b.is_empty() {
        return false;
    }
    if a.len() == b.len() {
        a == b
    } else if a.len() >= 7 && b.len() >= 7 {
        a.starts_with(&b) || b.starts_with(&a)
    } else {
        false
    }
}
