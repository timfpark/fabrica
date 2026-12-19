//! Read-only ADR 0023 evidence. Compatibility never enables an unwired dispatch path.

use crate::agent::AgentPullRequest;
use crate::backlog::LiveIssueState;
use crate::config::{
    BranchUpdatePolicy, FabricaConfig, MergeMode, MergeQueueRequirements, MergeStrategy,
    MergeTargetCapabilities,
};
use crate::convergence::CheckRunInfo;
use crate::governance::{QueueParameters, RepositoryRule, RequiredStatusCheck, audit_branch_rules};
use crate::marker::MarkerActor;
use chrono::{DateTime, Utc};

/// Discovery is an index only. Hydrate each candidate before evaluating its checkpoints.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryScan {
    Pending,
    Open,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryCursor {
    pub repo: String,
    pub author: String,
    pub scan: DeliveryScan,
    pub after: String,
    pub scanned: usize,
    pub total: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryPage {
    pub numbers: Vec<u64>,
    /// An empty author-filtered page can still have a continuation.
    pub next: Option<DeliveryCursor>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeFields {
    None,
    AutoMerge,
    All,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Withdrawal {
    DisableAutoMerge,
    Dequeue,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequestState<T> {
    NotQueried,
    /// Explicit null in a complete snapshot. Not evidence of cancellation or safe retry.
    Absent,
    Active(T),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoMergeRequest {
    pub enabled_by: Option<MarkerActor>,
    pub enabled_at: Option<DateTime<Utc>>,
    pub method: MergeStrategy,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueEntry {
    pub id: String,
    pub queue_id: Option<String>,
    pub enqueuer: Option<MarkerActor>,
    pub enqueued_at: DateTime<Utc>,
    pub state: String,
    pub base_sha: Option<String>,
    pub head_sha: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeliveryEventKind {
    Enabled(MergeStrategy),
    Disabled {
        reason: Option<String>,
        reason_code: Option<String>,
    },
    Added {
        queue_id: Option<String>,
    },
    Removed {
        queue_id: Option<String>,
        before_sha: Option<String>,
        reason: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryEvent {
    pub id: String,
    pub at: DateTime<Utc>,
    pub actor: Option<MarkerActor>,
    pub kind: DeliveryEventKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryMerge {
    pub at: DateTime<Utc>,
    pub sha: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryPr {
    pub repo: String,
    pub pr: AgentPullRequest,
    pub created_at: DateTime<Utc>,
    pub head_repo: Option<String>,
    pub base_sha: String,
    /// Only `merged` plus GitHub's `mergedAt` and `mergeCommit`, never a queue candidate.
    pub merged: Option<DeliveryMerge>,
    pub auto_merge: RequestState<AutoMergeRequest>,
    pub queue: RequestState<QueueEntry>,
    /// GitHub timeline order, including ties. IDs are opaque, not sequence numbers.
    pub events: Vec<DeliveryEvent>,
}

impl DeliveryPr {
    /// Match the observed revision. The caller still verifies ownership, lineage and trace.
    pub fn merge_for(&self, base_ref: &str, head_sha: &str) -> Option<&DeliveryMerge> {
        self.merged.as_ref().filter(|_| {
            !self.pr.is_fork && self.pr.base_ref == base_ref && self.pr.head_sha == head_sha
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryBranch {
    /// Live qualified ref, independently of the PR's retained head OID.
    pub tip: Option<String>,
    /// Ordered parents of the requested commit, even when the ref was reused or removed.
    pub parents: Vec<String>,
}

/// A check on an exact revision. A name or Actions URL alone does not identify its producer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryCheck {
    pub check: CheckRunInfo,
    pub app_id: Option<u64>,
    pub suite_id: Option<u64>,
}

/// A completed workflow and the complete job list of its actual attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryRun {
    pub workflow_id: u64,
    pub suite_id: u64,
    pub attempt: u32,
    pub event: String,
    pub branch: String,
    pub url: String,
    pub conclusion: String,
    pub jobs: Vec<DeliveryJob>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryJob {
    pub id: u64,
    pub check_id: u64,
    pub name: String,
    pub conclusion: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssueReopen {
    pub id: String,
    pub at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryIssue {
    pub state: LiveIssueState,
    pub last_reopen: Option<IssueReopen>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryOperation {
    Merge(MergeMode),
    UpdateBranch,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryEvidence {
    pub default_branch: String,
    pub rules: Vec<RepositoryRule>,
    pub allowed_methods: Vec<MergeStrategy>,
    pub auto_merge_enabled: bool,
    pub queue: Option<QueueParameters>,
    pub classic_checks: Vec<RequiredStatusCheck>,
    /// Producers observed together on one verified merge group, never on a PR head.
    pub group_checks: Vec<RequiredStatusCheck>,
    pub supported: Vec<DeliveryOperation>,
    pub granted: Vec<DeliveryOperation>,
}

impl DeliveryEvidence {
    pub fn check(&self, config: &FabricaConfig, branch: &str) -> Result<(), String> {
        if branch.is_empty() || self.default_branch != branch {
            return Err(format!(
                "GitHub default branch changed from {branch} to {}; restart after verifying the target",
                self.default_branch
            ));
        }
        let audit = audit_branch_rules(config, &self.rules);
        if !audit.errors.is_empty() {
            return Err(audit.errors.join("; "));
        }
        let merge = &config.merge;
        if merge.update_branch == BranchUpdatePolicy::ServerFirst {
            if !self.supported.contains(&DeliveryOperation::UpdateBranch) {
                return Err(
                    "merge.update_branch: server_first requires GitHub update-branch support"
                        .into(),
                );
            }
            if !self.granted.contains(&DeliveryOperation::UpdateBranch) {
                return Err(
                    "server_first requires contents and pull_requests write permission".into(),
                );
            }
        }
        for rule in &self.rules {
            if matches!(rule, RepositoryRule::Update) {
                return Err(
                    "the target restricts updates to bypass actors; agents cannot bypass rules"
                        .into(),
                );
            }
            if let RepositoryRule::MergeQueue { parameters } = rule
                && self.queue.as_ref() != Some(parameters)
            {
                return Err(
                    "merge_queue rule and live branch queue disagree; verify target rules".into(),
                );
            }
        }
        let required_queue = self
            .queue
            .as_ref()
            .map(|queue| {
                let method = match queue.merge_method.as_str() {
                    "MERGE" => MergeStrategy::Merge,
                    "SQUASH" => MergeStrategy::Squash,
                    "REBASE" => MergeStrategy::Rebase,
                    _ => return Err("unknown merge_queue method"),
                };
                Ok(MergeQueueRequirements {
                    method,
                    all_green: queue.grouping_strategy == "ALLGREEN",
                    group_ci_covered: self.group_ci_covered(),
                })
            })
            .transpose()?;
        let operation = DeliveryOperation::Merge(merge.mode);
        merge
            .check_target(&MergeTargetCapabilities {
                allowed_methods: self.allowed_methods.clone(),
                // The mandatory effective-rules audit above requires enforced PR protection.
                protected: self
                    .rules
                    .iter()
                    .any(|r| matches!(r, RepositoryRule::PullRequest { .. })),
                auto_merge_enabled: self.auto_merge_enabled,
                required_queue,
                api_supported: self.supported.contains(&operation),
                actor_permitted: self.granted.contains(&operation),
            })
            .map_err(str::to_owned)
    }

    fn group_ci_covered(&self) -> bool {
        let mut required = self.classic_checks.iter().collect::<Vec<_>>();
        for rule in &self.rules {
            match rule {
                RepositoryRule::RequiredStatusChecks { parameters } => {
                    required.extend(&parameters.required_status_checks);
                }
                // A matching job name alone cannot prove an organization-required workflow ran.
                RepositoryRule::Workflows => return false,
                _ => {}
            }
        }
        !required.is_empty()
            && required.iter().all(|check| {
                !check.context.trim().is_empty()
                    && !check.context.to_ascii_lowercase().starts_with("fabrica/")
                    && self.group_checks.iter().any(|producer| {
                        producer.context == check.context
                            && (check.integration_id.is_none()
                                || producer.integration_id == check.integration_id)
                    })
            })
    }

    /// Call only with fresh evidence and the live PR from the final eligibility read.
    pub fn check_dispatch(
        &self,
        config: &FabricaConfig,
        previous: &Self,
        pr: &AgentPullRequest,
        actor: &str,
    ) -> Result<(), String> {
        self.check(config, &previous.default_branch)?;
        // The live check above verifies the target and required producers. Optional
        // jobs, retries and result order belong to a particular group, not policy.
        if self.rules != previous.rules
            || self.allowed_methods != previous.allowed_methods
            || self.auto_merge_enabled != previous.auto_merge_enabled
            || self.queue != previous.queue
            || self.classic_checks != previous.classic_checks
            || self.supported != previous.supported
            || self.granted != previous.granted
        {
            return Err(
                "GitHub delivery evidence changed since preflight; recheck rules and grants".into(),
            );
        }
        if pr.base_ref != self.default_branch
            || pr.is_fork
            || !pr.is_authored_by(actor)
            || pr.head_ref.is_empty()
            || pr.head_ref == self.default_branch
            || pr.head_sha.is_empty()
        {
            return Err("delivery requires a same-repository, author-controlled head targeting the default branch".into());
        }
        Ok(())
    }
}
