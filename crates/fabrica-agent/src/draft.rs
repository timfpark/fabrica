use crate::runner::{AgentError, IssueAgentRunner};
use fabrica_core::agent::{AgentPullRequest, DraftTransitionOutcome};
use fabrica_core::config::LogLevel;
use fabrica_core::telemetry::{CorrelationContext, LogRecord, events};
use serde_json::{Map, json};
use std::collections::HashSet;
use std::sync::{LazyLock, Mutex};

static UNSUPPORTED_REPOS: LazyLock<Mutex<HashSet<String>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

pub(crate) enum DraftChange {
    CiPassed,
    Stage5Rework,
    Stage5PushNoCiWait,
    Stage6Entry,
}

impl IssueAgentRunner {
    pub(crate) fn draft_lifecycle_enabled(&self) -> bool {
        self.config.review.draft_pr_lifecycle
            && !UNSUPPORTED_REPOS
                .lock()
                .expect("draft capability cache poisoned")
                .contains(&self.ctx.repo.to_ascii_lowercase())
    }

    pub(crate) fn record_draft_unsupported(
        &self,
        corr: &CorrelationContext,
        operation: &str,
        status_code: Option<u16>,
        details: &str,
    ) {
        if UNSUPPORTED_REPOS
            .lock()
            .expect("draft capability cache poisoned")
            .insert(self.ctx.repo.to_ascii_lowercase())
        {
            self.ports.telemetry.emit(LogRecord::new(
                LogLevel::Warn,
                events::PR_DRAFT_UNSUPPORTED,
                corr,
                self.ports.runtime.now_utc(),
                Map::from_iter([
                    ("operation".into(), json!(operation)),
                    ("status_code".into(), json!(status_code)),
                    ("details".into(), json!(self.redact(details))),
                ]),
            ));
        }
    }

    pub(crate) async fn change_draft_state(
        &self,
        pr: &mut AgentPullRequest,
        change: DraftChange,
        corr: &CorrelationContext,
    ) -> Result<(), AgentError> {
        let (draft, reason) = match change {
            DraftChange::CiPassed => (false, "ci_passed"),
            DraftChange::Stage5Rework => (true, "stage5_rework"),
            DraftChange::Stage5PushNoCiWait if self.config.review.wait_for_ci => return Ok(()),
            DraftChange::Stage5PushNoCiWait => (false, "stage5_push_no_ci_wait"),
            DraftChange::Stage6Entry => (false, "stage6_entry"),
        };
        if pr.is_draft == draft
            || !self.draft_lifecycle_enabled()
            || !pr
                .author
                .as_deref()
                .is_some_and(|a| a.eq_ignore_ascii_case(&self.ctx.agent_login))
        {
            return Ok(());
        }

        let mut corr = corr.clone();
        // A pre-push conversion applies to the remote head, not the pending local commit.
        if draft {
            corr.head_sha = Some(pr.head_sha.clone());
        }
        let node_id = pr.node_id.as_deref();
        let outcome = if draft {
            self.ports.github.convert_pr_to_draft(node_id).await?
        } else {
            self.ports.github.mark_pr_ready_for_review(node_id).await?
        };
        match outcome {
            DraftTransitionOutcome::UnsupportedPlan { details } => {
                self.record_draft_unsupported(
                    &corr,
                    if draft {
                        "convert_to_draft"
                    } else {
                        "mark_ready"
                    },
                    None,
                    &details,
                );
                return Ok(());
            }
            DraftTransitionOutcome::Changed => self.ports.telemetry.emit(LogRecord::new(
                LogLevel::Info,
                events::PR_DRAFT_STATE_CHANGED,
                &corr,
                self.ports.runtime.now_utc(),
                Map::from_iter([
                    ("from".into(), json!(if draft { "ready" } else { "draft" })),
                    ("to".into(), json!(if draft { "draft" } else { "ready" })),
                    ("reason".into(), json!(reason)),
                ]),
            )),
            DraftTransitionOutcome::NoOp => {}
        }
        pr.is_draft = draft;
        Ok(())
    }
}
