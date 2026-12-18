//! Read-only ADR 0023 evidence. Compatibility never enables an unwired dispatch path.

use crate::agent::AgentPullRequest;
use crate::config::{
    BranchUpdatePolicy, FabricaConfig, MergeMode, MergeQueueRequirements, MergeStrategy,
    MergeTargetCapabilities,
};
use crate::governance::{QueueParameters, RepositoryRule, RequiredStatusCheck, audit_branch_rules};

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
