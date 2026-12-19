//! Author-only persistence for ADR 0023. These operations never dispatch a request.

use super::IssueAgentRunner;
use fabrica_core::agent::{AgentPortError, AgentPullRequest, LABEL_PENDING, has_any_label_ci};
use fabrica_core::attempt::is_valid_sha40;
use fabrica_core::marker::delivery::{
    DeliveryCheckpoint, DeliveryPhase, DeliveryRecord, DeliveryTarget, evaluate_delivery,
};

#[derive(Debug, PartialEq, Eq)]
pub struct DeliverySnapshot {
    pub indexed: bool,
    pub record: Option<DeliveryRecord>,
}

#[derive(Debug, PartialEq, Eq)]
#[must_use]
pub enum DeliveryWrite {
    /// This call posted and verified a new checkpoint.
    Recorded(DeliveryRecord),
    /// A previous process may already have acted. Never replay the operation.
    Observe(DeliveryRecord),
}

#[derive(Clone, Copy)]
enum SnapshotUse {
    Read,
    Record(DeliveryPhase),
    ReconcileIndex,
}

fn stopped(reason: &str) -> AgentPortError {
    AgentPortError::GitHub(format!("delivery checkpoint: {reason}"))
}

impl IssueAgentRunner {
    /// Read the full conversation even when the index is missing. `target` must come
    /// from independently verified lineage, not from a candidate marker or queue group.
    pub async fn read_delivery(
        &self,
        target: &DeliveryTarget,
    ) -> Result<DeliverySnapshot, AgentPortError> {
        self.delivery_snapshot(target, SnapshotUse::Read)
            .await
            .map(|(_, snapshot)| snapshot)
    }

    async fn delivery_snapshot(
        &self,
        target: &DeliveryTarget,
        purpose: SnapshotUse,
    ) -> Result<(AgentPullRequest, DeliverySnapshot), AgentPortError> {
        let repo = &self.ctx.repo;
        if target.repo != *repo || target.pr == 0 {
            return Err(stopped("unexpected repository or PR"));
        }
        let github = &self.ports.github;
        let pr = github.get_pr_uncached(repo, target.pr).await?.pr;
        let trace = self.verify_pr_trace_anchor(&pr, None).await;
        let comments = github.get_pr_conversation_comments(repo, target.pr).await?;
        let policy = self.config.trusted_actor_policy(&self.ctx.agent_login);
        let eval = evaluate_delivery(repo, &pr, trace.as_ref(), target, &comments, &policy);
        self.emit_comment_marker_rejections(
            &self.pr_corr(Some(target.issue), target.pr, None),
            target.pr,
            &eval.rejections,
        );
        if !pr.is_authored_by(&self.ctx.agent_login)
            || pr.is_fork
            || pr.number != target.pr
            || pr.base_ref != self.ctx.default_branch
            || !is_valid_sha40(&pr.head_sha)
            || trace.is_none_or(|anchor| anchor.issue != target.issue)
        {
            return Err(stopped("PR ownership, linkage or lineage mismatch"));
        }
        if eval.conflict {
            return Err(stopped("unresolved or conflicting delivery history"));
        }
        if pr.head_sha != target.head_sha {
            let allowed = match purpose {
                SnapshotUse::Read | SnapshotUse::Record(DeliveryPhase::Retired) => {
                    eval.record.is_some()
                }
                SnapshotUse::Record(_) => false,
                SnapshotUse::ReconcileIndex => eval
                    .record
                    .as_ref()
                    .is_some_and(|r| r.checkpoint.phase == DeliveryPhase::Retired),
            };
            if !allowed {
                return Err(stopped("PR head changed"));
            }
        }
        let indexed = has_any_label_ci(&pr.labels, &[LABEL_PENDING]);
        Ok((
            pr,
            DeliverySnapshot {
                indexed,
                record: eval.record,
            },
        ))
    }

    fn check_new_intent(
        &self,
        pr: &AgentPullRequest,
        target: &DeliveryTarget,
    ) -> Result<(), AgentPortError> {
        if !self.can_advance_owned_pr(pr)
            || self
                .ports
                .git
                .remote_branch_sha(&self.ctx.default_branch)?
                .as_deref()
                != Some(&target.target_sha)
        {
            return Err(stopped("PR or target changed before dispatch"));
        }
        Ok(())
    }

    async fn set_delivery_index(
        &self,
        target: &DeliveryTarget,
        present: bool,
        prior: &DeliverySnapshot,
    ) -> Result<AgentPullRequest, AgentPortError> {
        let github = &self.ports.github;
        if present {
            github
                .add_issue_labels(&self.ctx.repo, target.pr, &[LABEL_PENDING.into()])
                .await?;
        } else {
            github
                .remove_issue_label(&self.ctx.repo, target.pr, LABEL_PENDING)
                .await?;
        }
        let (pr, after) = self
            .delivery_snapshot(target, SnapshotUse::ReconcileIndex)
            .await?;
        if after.indexed != present || after.record != prior.record {
            return Err(stopped(
                "pending label or checkpoint changed during read-back",
            ));
        }
        Ok(pr)
    }

    /// Repair an active index, or clean up after `done` or durable retirement.
    /// Call for retirement only once the next state is durable.
    pub async fn reconcile_delivery_index(
        &mut self,
        target: &DeliveryTarget,
    ) -> Result<DeliverySnapshot, AgentPortError> {
        let (_, mut snapshot) = self
            .delivery_snapshot(target, SnapshotUse::ReconcileIndex)
            .await?;
        let record = snapshot
            .record
            .as_ref()
            .ok_or_else(|| stopped("missing trusted intent"))?;
        let pending = !record.checkpoint.phase.terminal();
        if snapshot.indexed != pending {
            self.set_delivery_index(target, pending, &snapshot).await?;
            snapshot.indexed = pending;
        }
        Ok(snapshot)
    }

    /// Append once under the author singleton. A failed or ambiguous write is never
    /// retried here. Only a newly recorded intent can precede a first dispatch.
    /// Before retiring a prior head, verify the update outcome or merge request
    /// inactivity independently. A head change alone proves neither.
    pub async fn record_delivery(
        &mut self,
        checkpoint: &DeliveryCheckpoint,
    ) -> Result<DeliveryWrite, AgentPortError> {
        let target = &checkpoint.target;
        let body = checkpoint
            .format_comment_line()
            .map_err(|_| stopped("invalid checkpoint"))?;
        if self.redact(&body) != body {
            return Err(stopped("redaction would change checkpoint"));
        }
        let phase = checkpoint.phase;
        let purpose = SnapshotUse::Record(phase);
        let (pr, before) = self.delivery_snapshot(target, purpose).await?;
        if let Some(record) = &before.record
            && (phase == DeliveryPhase::Intent || phase == record.checkpoint.phase)
        {
            return Ok(DeliveryWrite::Observe(record.clone()));
        }
        let previous = before.record.as_ref().map(|r| r.checkpoint.phase);
        if !phase.can_follow(previous, target.operation) {
            return Err(stopped("missing intent or invalid phase transition"));
        }
        if phase == DeliveryPhase::Intent {
            if before.indexed {
                return Err(stopped("pending label without trusted intent"));
            }
            self.check_new_intent(&pr, target)?;
            let indexed = self.set_delivery_index(target, true, &before).await?;
            self.check_new_intent(&indexed, target)?;
        } else if !before.indexed && pr.head_sha == target.head_sha {
            // A moved head permits only retirement, never re-indexing stale work.
            return Err(stopped("repair pending index before advancing"));
        }
        let id = self
            .ports
            .github
            .record_delivery_comment(&self.ctx.repo, target.pr, &body)
            .await?
            .ok_or_else(|| stopped("unconfirmed comment ID; observe before proceeding"))?;
        let (pr, after) = self.delivery_snapshot(target, purpose).await?;
        let expected_index = before.indexed || phase == DeliveryPhase::Intent;
        let record = after
            .record
            .filter(|r| {
                after.indexed == expected_index
                    && r.comment_id == id.get()
                    && r.checkpoint == *checkpoint
            })
            .ok_or_else(|| stopped("unverified checkpoint read-back"))?;
        if phase == DeliveryPhase::Intent {
            self.check_new_intent(&pr, target)?;
        }
        Ok(DeliveryWrite::Recorded(record))
    }
}
