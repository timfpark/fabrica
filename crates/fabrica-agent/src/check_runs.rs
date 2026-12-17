use crate::runner::{AgentError, IssueAgentRunner};
use fabrica_core::agent::{AgentIssue, AgentPortError, AgentPullRequest, LocalGateCommandResult};
use fabrica_core::check_run::{
    CheckConclusion, CheckGate, CheckRunError, CheckRunRequest, parse_check_annotations,
};
use fabrica_core::completion::{HumanMergeGateDecision, evaluate_human_merge_gate};
use fabrica_core::config::{GitHubCheckRunsMode, LogLevel};
use fabrica_core::convergence::CiCheckKind;
use fabrica_core::telemetry::{CorrelationContext, EscalationCheck, LogRecord, events};
use serde_json::{Map, json};
use std::path::Path;
use std::sync::atomic::Ordering;

impl IssueAgentRunner {
    pub(crate) fn check_runs_enabled(&self) -> bool {
        self.config.checks.github_check_runs.mode != GitHubCheckRunsMode::Off
            && self.checks_write.load(Ordering::Relaxed)
    }

    fn check_request<'a>(
        &self,
        corr: &'a CorrelationContext,
        gate: CheckGate,
        conclusion: Option<CheckConclusion>,
        summary: &'a str,
    ) -> CheckRunRequest<'a> {
        CheckRunRequest {
            gate,
            issue_number: corr
                .issue_number
                .or(corr.pr_number)
                .expect("issue or PR context"),
            pr_number: corr.pr_number.unwrap_or(0),
            head_sha: corr.head_sha.as_deref().expect("pushed or claimed head"),
            conclusion,
            title: gate.slug(),
            summary,
            text: None,
            annotations: vec![],
            config: self.config.checks.github_check_runs,
        }
    }

    fn check_failed(
        &self,
        corr: &CorrelationContext,
        gate: CheckGate,
        conclusion: Option<CheckConclusion>,
        error: &CheckRunError,
    ) -> Result<(), AgentError> {
        let mode = self.config.checks.github_check_runs.mode;
        let fallback = mode == GitHubCheckRunsMode::Auto;
        if fallback && matches!(error.http_status, Some(403 | 404 | 501)) {
            self.checks_write.store(false, Ordering::Relaxed);
        }
        let details = self.redact(&error.details);
        let mut fields = Map::new();
        fields.insert(
            "check_name".into(),
            json!(format!("fabrica/{}", gate.slug())),
        );
        fields.insert("http_status".into(), json!(error.http_status));
        fields.insert("conclusion".into(), json!(conclusion));
        fields.insert("mode".into(), json!(mode));
        fields.insert("degraded_to_fallback".into(), json!(fallback));
        fields.insert("details".into(), json!(details));
        self.ports.telemetry.emit(LogRecord::new(
            LogLevel::Warn,
            events::CHECK_RUN_PUBLISH_FAILED,
            corr,
            self.ports.runtime.now_utc(),
            fields,
        ));
        // Cancellation is cleanup: never replace the original review outcome or error.
        let cancelling_review =
            gate == CheckGate::PeerReview && conclusion == Some(CheckConclusion::Cancelled);
        if !fallback && !cancelling_review {
            return Err(AgentPortError::GitHub(format!(
                "Failed to publish fabrica/{}: {details}",
                gate.slug()
            ))
            .into());
        }
        Ok(())
    }

    async fn publish_check(
        &self,
        corr: &CorrelationContext,
        request: &CheckRunRequest<'_>,
    ) -> Result<Option<EscalationCheck>, AgentError> {
        let result = match self
            .ports
            .github
            .upsert_check_run(&self.ctx.repo, request)
            .await
        {
            Ok(result) => result,
            Err(error) => {
                self.check_failed(corr, request.gate, request.conclusion, &error)?;
                return Ok(None);
            }
        };
        let mut fields = Map::new();
        fields.insert(
            "check_name".into(),
            json!(format!("fabrica/{}", request.gate.slug())),
        );
        fields.insert("check_run_id".into(), json!(result.check_run_id));
        fields.insert(
            "status".into(),
            json!(if request.conclusion.is_some() {
                "completed"
            } else {
                "in_progress"
            }),
        );
        fields.insert("conclusion".into(), json!(request.conclusion));
        fields.insert("annotations_count".into(), json!(result.annotations_count));
        fields.insert("updated".into(), json!(result.updated));
        self.ports.telemetry.emit(LogRecord::new(
            LogLevel::Info,
            events::CHECK_RUN_PUBLISHED,
            corr,
            self.ports.runtime.now_utc(),
            fields,
        ));
        Ok(Some(EscalationCheck {
            check_kind: CiCheckKind::CheckRun,
            check_id: result.check_run_id,
            workflow_run_id: None,
        }))
    }

    pub(crate) async fn publish_push_checks(
        &self,
        corr: &CorrelationContext,
        workdir: &Path,
        issue: &AgentIssue,
        pr: Option<&AgentPullRequest>,
        local: Option<&LocalGateCommandResult>,
        published: &mut Vec<EscalationCheck>,
    ) -> Result<Option<String>, AgentError> {
        if pr.is_some_and(|pr| {
            !pr.author
                .as_deref()
                .is_some_and(|a| a.eq_ignore_ascii_case(&self.ctx.agent_login))
        }) {
            return Ok(None);
        }
        let (conclusion, summary) = match local {
            Some(result) => (
                CheckConclusion::Success,
                format!(
                    "`{}` passed in {}ms",
                    self.redact(&result.command),
                    result.duration_ms
                ),
            ),
            None => (
                CheckConclusion::Skipped,
                "Skipped (`checks.local_command: null`)".into(),
            ),
        };
        // Never carry a previous head's Check Run link or a skipped gate's old pass forward.
        let fallback = pr
            .filter(|p| p.body.contains("[fabrica/local-check]") || local.is_none())
            .map(|_| summary.clone());
        if !self.check_runs_enabled() {
            return Ok(fallback);
        }
        let mut request =
            self.check_request(corr, CheckGate::LocalCheck, Some(conclusion), &summary);
        let diff = self.ports.git.compute_pr_diff(
            workdir,
            pr.map_or(&self.ctx.default_branch, |pr| &pr.base_ref),
            request.head_sha,
        );
        let text = local.map(|result| self.redact(&result.output_tail));
        request.text = text.as_deref();
        if request.config.annotations
            && let Some(log) = request.text
        {
            let files = diff
                .as_ref()
                .map_or(&[][..], |d| d.changed_files.as_slice());
            request.annotations = parse_check_annotations(log, files);
        }
        let local_check = self.publish_check(corr, &request).await?;
        // Keep successful writes even if a later enforced gate fails.
        published.extend(local_check);
        if self.check_runs_enabled() {
            match diff {
                Ok(diff) => {
                    let gate = evaluate_human_merge_gate(
                        &diff.changed_files,
                        &self.config.merge.require_human_paths,
                        pr.map_or(&[], |p| p.labels.as_slice()),
                        &issue.labels,
                    );
                    published.extend(self.publish_human_gate(corr, &gate, None, false).await?);
                }
                Err(err) => self.check_failed(
                    corr,
                    CheckGate::HumanMergeGate,
                    None,
                    &CheckRunError {
                        http_status: None,
                        details: err.to_string(),
                    },
                )?,
            }
        }
        Ok(local_check
            .map(|check| {
                format!(
                    "{summary} - [fabrica/local-check](https://github.com/{}/runs/{})",
                    self.ctx.repo, check.check_id
                )
            })
            .or(fallback))
    }

    pub(crate) async fn publish_human_gate(
        &self,
        corr: &CorrelationContext,
        gate: &HumanMergeGateDecision,
        approver: Option<&str>,
        manual_merge: bool,
    ) -> Result<Option<EscalationCheck>, AgentError> {
        if !self.check_runs_enabled() {
            return Ok(None);
        }
        let (conclusion, mut summary) = if let Some(login) = approver {
            (
                CheckConclusion::Success,
                format!("Human approval verified for this head by @{login}."),
            )
        } else if gate.requires_human_merge {
            (
                CheckConclusion::ActionRequired,
                "An authorized human must approve this exact head.".into(),
            )
        } else {
            (
                CheckConclusion::Skipped,
                "No reserved paths or require-human-merge labels.".into(),
            )
        };
        if manual_merge {
            summary.push_str(" A manual merge is required for workflow changes (missing `workflows` permission).");
        }
        let request =
            self.check_request(corr, CheckGate::HumanMergeGate, Some(conclusion), &summary);
        self.publish_check(corr, &request).await
    }

    pub(crate) async fn publish_peer_review(
        &self,
        corr: &CorrelationContext,
        pr: &AgentPullRequest,
        conclusion: Option<CheckConclusion>,
        summary: &str,
    ) -> Result<Option<EscalationCheck>, AgentError> {
        if self.check_runs_enabled()
            && pr.author.as_deref().is_some_and(|author| {
                !author.trim().is_empty()
                    && !author.trim().eq_ignore_ascii_case(&self.ctx.agent_login)
            })
        {
            let request = self.check_request(corr, CheckGate::PeerReview, conclusion, summary);
            return self.publish_check(corr, &request).await;
        }
        Ok(None)
    }
}
