use super::{
    CheckRunsEnvelope, CombinedCommitStatus, GhAuth, GhClient, GhCommandOutput, GhError,
    GhExecutor, GhPullRequest, RequestPolicy, url_encode_query_component,
};
use crate::agent_adapter::map_pr;
use base64::{Engine, engine::general_purpose::STANDARD};
use chrono::{DateTime, Utc};
use fabrica_core::agent::{AgentPortError, AgentPullRequest, ObservationPort};
use fabrica_core::convergence::{CheckRunInfo, CiCheckKind};
use fabrica_core::copilot::BoxFuture;
use fabrica_core::http::{RateLimitInfo, link_header_has_next_rel};
use fabrica_core::telemetry::sha256_hex;
use serde::Deserialize;
use std::fmt::Write;
use std::time::{Duration, Instant};

#[derive(Default)]
pub(super) struct Quota {
    rest_available: bool,
    resume: Option<Instant>,
}

impl Quota {
    pub(super) fn record(
        &mut self,
        limit: &RateLimitInfo,
        now: DateTime<Utc>,
        throttled: bool,
        graphql: bool,
    ) {
        if !graphql {
            self.rest_available = limit.remaining.is_some_and(|n| n > 25);
        }
        let mut delay = limit.retry_after_seconds.unwrap_or_default();
        if throttled || limit.remaining.is_some_and(|n| n <= 25) {
            let reset = limit.reset_at.and_then(|at| (at - now).to_std().ok());
            delay = delay.max(reset.map_or(60, |d| d.as_secs()));
        }
        if delay > 0 {
            let until = Instant::now().checked_add(Duration::from_secs(delay));
            self.resume = self.resume.max(until);
        }
    }
}

impl<E: GhExecutor> GhClient<E> {
    pub(super) async fn run_observation(
        &self,
        args: &[String],
    ) -> Result<GhCommandOutput, GhError> {
        let token = match &self.auth {
            GhAuth::StaticToken(token) => token.clone(),
            GhAuth::AgentApp(provider) => Some(provider.observation_token().ok_or_else(|| {
                GhError::SpawnFailed("observation deferred until foreground token renewal".into())
            })?),
        };
        self.run_with_token(args, None, token.as_ref()).await
    }

    async fn observe_get<T: serde::de::DeserializeOwned>(
        &self,
        endpoint: &str,
        collection_page: bool,
    ) -> Result<T, AgentPortError> {
        let response = self
            .request("GET", endpoint, None, true, RequestPolicy::Observation)
            .await
            .map_err(|e| AgentPortError::GitHub(e.to_string()))?;
        if !collection_page
            && response
                .link
                .as_deref()
                .is_some_and(link_header_has_next_rel)
        {
            return Err(AgentPortError::GitHub(
                "observation requires foreground pagination".into(),
            ));
        }
        serde_json::from_str(&response.body)
            .map_err(|e| AgentPortError::GitHub(self.redact(&e.to_string())))
    }
}

impl<E: GhExecutor> ObservationPort for GhClient<E> {
    fn retry_after(&self) -> Duration {
        let quota = self.observation_quota.lock().expect("quota lock");
        let delay = quota.resume.map_or(Duration::ZERO, |at| {
            at.saturating_duration_since(Instant::now())
        });
        if quota.rest_available {
            delay
        } else {
            delay.max(Duration::from_secs(30))
        }
    }

    fn policy_revision<'a>(
        &'a self,
        repo: &'a str,
        branch: &'a str,
    ) -> BoxFuture<'a, Result<String, AgentPortError>> {
        #[derive(Deserialize)]
        struct Blob {
            content: String,
        }
        Box::pin(async move {
            let endpoint = format!(
                "/repos/{repo}/contents/.fabrica/config.yml?ref={}",
                url_encode_query_component(branch)
            );
            let blob: Blob = self.observe_get(&endpoint, false).await?;
            let bytes = STANDARD
                .decode(blob.content.replace(['\r', '\n'], ""))
                .map_err(|_| AgentPortError::GitHub("invalid configuration blob".into()))?;
            let yaml = std::str::from_utf8(&bytes)
                .map_err(|_| AgentPortError::GitHub("invalid configuration encoding".into()))?;
            Ok(sha256_hex(yaml.trim().as_bytes()))
        })
    }

    fn open_page<'a>(
        &'a self,
        repo: &'a str,
        page: u32,
    ) -> BoxFuture<'a, Result<Vec<AgentPullRequest>, AgentPortError>> {
        Box::pin(async move {
            let mut endpoint = format!("/repos/{repo}/pulls?state=open&per_page=100");
            if page > 1 {
                write!(endpoint, "&page={page}").expect("write to string");
            }
            let prs: Vec<GhPullRequest> = self.observe_get(&endpoint, true).await?;
            if prs.len() >= 100 {
                self.evict_etag_cache("GET", &endpoint);
            }
            Ok(prs.into_iter().map(map_pr).collect())
        })
    }

    fn pull_request<'a>(
        &'a self,
        repo: &'a str,
        number: u64,
    ) -> BoxFuture<'a, Result<AgentPullRequest, AgentPortError>> {
        Box::pin(async move {
            self.observe_get(&format!("/repos/{repo}/pulls/{number}"), false)
                .await
                .map(map_pr)
        })
    }

    fn checks<'a>(
        &'a self,
        repo: &'a str,
        head: &'a str,
        kind: CiCheckKind,
    ) -> BoxFuture<'a, Result<Vec<CheckRunInfo>, AgentPortError>> {
        Box::pin(async move {
            let head = url_encode_query_component(head);
            let resource = match kind {
                CiCheckKind::CheckRun => "check-runs",
                CiCheckKind::CommitStatus => "status",
            };
            let endpoint = format!("/repos/{repo}/commits/{head}/{resource}?per_page=100");
            let (total, checks): (_, Vec<_>) = match kind {
                CiCheckKind::CheckRun => {
                    let page: CheckRunsEnvelope = self.observe_get(&endpoint, false).await?;
                    (
                        page.total_count,
                        page.check_runs
                            .into_iter()
                            .map(super::GhCheckRun::into_check_run_info)
                            .collect(),
                    )
                }
                CiCheckKind::CommitStatus => {
                    let page: CombinedCommitStatus = self.observe_get(&endpoint, false).await?;
                    (
                        page.total_count,
                        page.statuses
                            .into_iter()
                            .map(super::GhCommitStatus::into_check_run_info)
                            .collect(),
                    )
                }
            };
            // A 304 without a Link header cannot rule out a newly appended page.
            if checks.len() >= 100 || total.is_some_and(|count| checks.len() < count) {
                self.evict_etag_cache("GET", &endpoint);
                return Err(AgentPortError::GitHub(
                    "full or incomplete CI page requires foreground pagination".into(),
                ));
            }
            Ok(checks)
        })
    }
}
