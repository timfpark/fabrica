use super::{
    ApiPrProvenanceUser, ConditionalResponse, GitHubTimelineClientError as Error,
    HttpGitHubTimelineClient, RawConditionalFetch, TimelineRequest, parse_actor_user_type,
    validate_repo_slug,
};
use chrono::{DateTime, Utc};
use fabrica_core::marker::MarkerActor;
use fabrica_core::merge_ci::VerifiedMerge;
use fabrica_core::regression::{Command, Decision, RegressionEvidence, Report, parse_command};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};

const MAX_ACTORS: usize = 4;
const MAX_PROOFS: usize = 4;

#[derive(Deserialize)]
struct Comment {
    id: u64,
    issue_url: String,
    user: Option<ApiPrProvenanceUser>,
    body: String,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

#[derive(Deserialize)]
struct Proof {
    sha: String,
}

impl HttpGitHubTimelineClient {
    async fn verify_regression_proof(
        &self,
        repo: &str,
        base: &str,
        sha: &str,
    ) -> Result<bool, Error> {
        let url = format!("{base}/git/commits/{sha}");
        match self
            .send_request(repo, &url, TimelineRequest::Get(None))
            .await?
        {
            RawConditionalFetch::NotFound { .. } => Ok(false),
            RawConditionalFetch::NotModified { .. } => {
                Err(Error::Request("unexpected 304 on evidence read".into()))
            }
            RawConditionalFetch::Modified { page, .. } => {
                if !serde_json::from_str::<Proof>(&page.body).is_ok_and(|proof| proof.sha == sha) {
                    return Err(Error::Request(
                        "unverified regression evidence commit".into(),
                    ));
                }
                Ok(true)
            }
        }
    }

    pub(super) async fn read_regressions(
        &self,
        merge: &VerifiedMerge,
    ) -> Result<RegressionEvidence, Error> {
        let repo = &merge.key.repo;
        let (owner, name) = validate_repo_slug(repo)?;
        let base = format!("{}/repos/{repo}", self.api_base_url.trim_end_matches('/'));
        let issue = format!("{base}/issues/{}", merge.key.pr_number);
        let url = format!("{issue}/comments?per_page=100");
        let ConditionalResponse::Modified { value, .. } =
            self.get_paginated::<Comment>(repo, &url, None).await?
        else {
            return Err(Error::Request("unexpected 304 on regression read".into()));
        };
        let mut evidence = RegressionEvidence {
            delivery: merge.clone(),
            reports: Vec::new(),
            source_through: value.before,
        };
        let mut ids = HashSet::new();
        let mut permissions = HashMap::new();
        let mut proofs = HashMap::new();
        for comment in value.items {
            if comment.id == 0
                || !ids.insert(comment.id)
                || !comment.issue_url.eq_ignore_ascii_case(&issue)
            {
                return Err(Error::Request("ambiguous regression comment source".into()));
            }
            let command = parse_command(&comment.body, merge);
            if matches!(command, Command::Discussion) || comment.created_at < merge.merged_at {
                continue;
            }
            let Some(user) = comment.user else {
                evidence.source_through = None;
                continue;
            };
            let mut actor = MarkerActor::new(user.login);
            actor.user_type = parse_actor_user_type(user.user_type.as_deref());
            if actor.is_bot() || self.trusted_actor_policy.is_in_trusted_pool(&actor.login) {
                continue;
            }
            if !actor.is_explicit_non_bot_user() {
                evidence.source_through = None;
                continue;
            }
            if !permissions.contains_key(&actor.login) {
                if permissions.len() >= MAX_ACTORS {
                    return Err(Error::Request(
                        "regression permission budget exceeded".into(),
                    ));
                }
                let permission = self
                    .fetch_collaborator_permission(repo, owner, name, &actor.login)
                    .await?;
                permissions.insert(actor.login.clone(), permission);
            }
            actor.collaborator_permission = permissions[&actor.login];
            if actor.collaborator_permission.is_none() {
                evidence.source_through = None;
                continue;
            }
            if !self.trusted_actor_policy.is_authorized_human(&actor) {
                continue;
            }
            // An edit can change the meaning without changing the author or creation time.
            if comment.updated_at != comment.created_at {
                evidence.source_through = None;
                continue;
            }
            let Command::Valid { incident, decision } = command else {
                evidence.source_through = None;
                continue;
            };
            if let Decision::Reproducer(sha) | Decision::VerifiedFix(sha) = &decision {
                if !proofs.contains_key(sha) {
                    if proofs.len() >= MAX_PROOFS {
                        return Err(Error::Request("regression evidence budget exceeded".into()));
                    }
                    let verified = self.verify_regression_proof(repo, &base, sha).await?;
                    proofs.insert(sha.clone(), verified);
                }
                if !proofs[sha] {
                    evidence.source_through = None;
                    continue;
                }
            }
            evidence.reports.push(Report {
                comment_id: comment.id,
                actor: actor.login,
                at: comment.created_at,
                incident,
                decision,
            });
        }
        Ok(evidence)
    }
}
