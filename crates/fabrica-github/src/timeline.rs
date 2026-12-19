use crate::app::{DEFAULT_GITHUB_API_BASE_URL, mint_read_only_installation_token_with_base_url};
use crate::gh::{GraphqlResponse, is_rate_limit_message, read_closing_issues};
use chrono::{DateTime, Duration, SubsecRound, Utc};
use fabrica_core::agent::pr_body_links_issue_authoritatively;
use fabrica_core::config::parse_trusted_agent_logins_csv;
use fabrica_core::diagnostics::validate_read_only_token;
use fabrica_core::http::{parse_http_date, parse_next_link_url, requested_per_page};
use fabrica_core::marker::{
    ActorUserType, CollaboratorPermission, MarkerActor, TraceVerificationContext,
    TrustedActorPolicy,
};
use fabrica_core::merge_ci::{MergeCi, MergeKey, VerifiedMerge};
use fabrica_core::secret::{SecretRedactor, SecretString};
use fabrica_core::telemetry_api::{
    BoxFuture, ConditionalResponse, GitHubIssueSnapshot, GitHubPrSnapshot, GitHubTimelineBatch,
    GitHubTimelineClient, GitHubTimelineClientError, GitHubTimelineCoverage, GitHubTimelineTarget,
    LegacyTimelineLink, StoredGitHubTimelineEvent,
};
use fabrica_core::webhook::{ReviewState, TimelineChange};
use reqwest::header::{
    ACCEPT, AUTHORIZATION, DATE, ETAG, HeaderMap, IF_NONE_MATCH, LINK, RETRY_AFTER,
};
use reqwest::{Client, StatusCode};
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::num::NonZeroU64;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::Duration as StdDuration;
use tokio::sync::Mutex as AsyncMutex;
use url::Url;

mod merge_ci;
mod regressions;
mod reversals;

/// Default TCP connect timeout for [`HttpGitHubTimelineClient`].
pub const DEFAULT_TIMELINE_CONNECT_TIMEOUT: StdDuration = StdDuration::from_secs(10);
/// Default per-request timeout for [`HttpGitHubTimelineClient`].
pub const DEFAULT_TIMELINE_REQUEST_TIMEOUT: StdDuration = StdDuration::from_secs(30);
/// Default safety cap on REST pages followed per paginated timeline/issues read.
pub const DEFAULT_TIMELINE_MAX_PAGINATION_PAGES: usize = 20;

const TOKEN_REFRESH_MARGIN_SECS: i64 = 300;
const GITHUB_API_VERSION_HEADER: &str = "X-GitHub-Api-Version";
const GITHUB_API_VERSION: &str = "2022-11-28";

fn build_timeline_http_client(
    connect_timeout: StdDuration,
    request_timeout: StdDuration,
    redactor: &SecretRedactor,
) -> Result<Client, GitHubTimelineClientError> {
    Client::builder()
        .user_agent(format!("fabrica-github/{}", env!("CARGO_PKG_VERSION")))
        .connect_timeout(connect_timeout)
        .timeout(request_timeout)
        .build()
        .map_err(|e| GitHubTimelineClientError::Request(redactor.redact(&e.to_string())))
}

/// Configured read-only GitHub credential source for [`HttpGitHubTimelineClient`] (ADR 0007).
#[derive(Debug, Clone)]
pub enum TimelineCredentialSource {
    /// Shared read-only GitHub App (`FABRICA_GITHUB_READ_APP_ID` + `FABRICA_GITHUB_READ_APP_KEY_FILE`).
    GitHubApp { app_id: String, key_file: PathBuf },
    /// Fine-grained read-only PAT (`github_pat_...`) or installation token (`ghs_...`).
    ReadOnlyToken(SecretString),
}

#[derive(Debug, Clone)]
struct CachedRepoToken {
    token: SecretString,
    expires_at: DateTime<Utc>,
}

/// Concrete [`GitHubTimelineClient`] adapter backed by pure-Rust `rustls` (`reqwest`)
/// using strictly read-only GitHub credentials and conditional `ETag` polling (ADR 0007).
#[derive(Debug)]
pub struct HttpGitHubTimelineClient {
    credential_source: TimelineCredentialSource,
    api_base_url: String,
    max_pagination_pages: usize,
    http: Client,
    redactor: Arc<RwLock<SecretRedactor>>,
    cached_tokens: AsyncMutex<BTreeMap<String, CachedRepoToken>>,
    trusted_actor_policy: TrustedActorPolicy,
    backlog_issues: RwLock<BTreeMap<String, u64>>,
}

impl HttpGitHubTimelineClient {
    /// Constructs a new read-only [`HttpGitHubTimelineClient`].
    pub fn new(
        credential_source: TimelineCredentialSource,
        mut redactor: SecretRedactor,
    ) -> Result<Self, GitHubTimelineClientError> {
        match &credential_source {
            TimelineCredentialSource::GitHubApp { app_id, key_file } => {
                if app_id.trim().is_empty() {
                    return Err(GitHubTimelineClientError::Auth(
                        "read-only GitHub App ID must not be empty".to_string(),
                    ));
                }
                if key_file.as_os_str().is_empty() {
                    return Err(GitHubTimelineClientError::Auth(
                        "read-only GitHub App key file path must not be empty".to_string(),
                    ));
                }
            }
            TimelineCredentialSource::ReadOnlyToken(token) => {
                redactor.register(token);
                validate_read_only_token(token.expose(), None)
                    .map_err(|e| GitHubTimelineClientError::Auth(e.to_string()))?;
            }
        }

        let http = build_timeline_http_client(
            DEFAULT_TIMELINE_CONNECT_TIMEOUT,
            DEFAULT_TIMELINE_REQUEST_TIMEOUT,
            &redactor,
        )?;

        Ok(Self {
            credential_source,
            api_base_url: DEFAULT_GITHUB_API_BASE_URL.to_string(),
            max_pagination_pages: DEFAULT_TIMELINE_MAX_PAGINATION_PAGES,
            http,
            redactor: Arc::new(RwLock::new(redactor)),
            cached_tokens: AsyncMutex::new(BTreeMap::new()),
            trusted_actor_policy: TrustedActorPolicy::default(),
            backlog_issues: RwLock::new(BTreeMap::new()),
        })
    }

    /// Constructs a client backed by a shared read-only GitHub App installation.
    pub fn from_read_only_app(
        app_id: impl Into<String>,
        key_file: impl Into<PathBuf>,
        redactor: SecretRedactor,
    ) -> Result<Self, GitHubTimelineClientError> {
        Self::new(
            TimelineCredentialSource::GitHubApp {
                app_id: app_id.into(),
                key_file: key_file.into(),
            },
            redactor,
        )
    }

    /// Constructs a client backed by a validated fine-grained read-only GitHub token.
    pub fn from_read_only_token(
        token: SecretString,
        redactor: SecretRedactor,
    ) -> Result<Self, GitHubTimelineClientError> {
        Self::new(TimelineCredentialSource::ReadOnlyToken(token), redactor)
    }

    /// Constructs a client from ADR 0007 environment variables:
    /// `FABRICA_GITHUB_READ_APP_ID` + `FABRICA_GITHUB_READ_APP_KEY_FILE`, falling back to
    /// `FABRICA_GITHUB_READ_TOKEN` or `GH_TOKEN`.
    ///
    /// Also honors `FABRICA_TRUSTED_AGENT_LOGINS` when set to populate ADR 0016 Tier 1
    /// `fabrica:trace` verification policy for fork pull requests.
    pub fn from_env(redactor: SecretRedactor) -> Result<Self, GitHubTimelineClientError> {
        let app_id = std::env::var("FABRICA_GITHUB_READ_APP_ID")
            .ok()
            .filter(|v| !v.trim().is_empty());
        let key_file = std::env::var("FABRICA_GITHUB_READ_APP_KEY_FILE")
            .ok()
            .filter(|v| !v.trim().is_empty());

        let mut client = if let (Some(app_id), Some(key_file)) = (app_id, key_file) {
            Self::from_read_only_app(app_id, key_file, redactor)?
        } else if let Ok(token) = std::env::var("FABRICA_GITHUB_READ_TOKEN")
            && !token.trim().is_empty()
        {
            Self::from_read_only_token(SecretString::new(token), redactor)?
        } else if let Ok(token) = std::env::var("GH_TOKEN")
            && !token.trim().is_empty()
        {
            Self::from_read_only_token(SecretString::new(token), redactor)?
        } else {
            return Err(GitHubTimelineClientError::Auth(
                "missing read-only GitHub credentials: set FABRICA_GITHUB_READ_APP_ID + FABRICA_GITHUB_READ_APP_KEY_FILE or a read-only FABRICA_GITHUB_READ_TOKEN / GH_TOKEN".to_string(),
            ));
        };

        if let Ok(raw_trusted) = std::env::var("FABRICA_TRUSTED_AGENT_LOGINS")
            && !raw_trusted.trim().is_empty()
        {
            let logins =
                parse_trusted_agent_logins_csv("FABRICA_TRUSTED_AGENT_LOGINS", &raw_trusted)
                    .map_err(|e| GitHubTimelineClientError::Auth(e.to_string()))?;
            client.trusted_actor_policy = TrustedActorPolicy::new("", logins);
        }

        Ok(client)
    }

    /// Overrides the GitHub REST API base URL (primarily for tests or GitHub Enterprise).
    #[must_use]
    pub fn with_api_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.api_base_url = base_url.into();
        self
    }

    /// Overrides the deterministic safety cap on REST pages followed per paginated read
    /// (minimum `1`).
    #[must_use]
    pub fn with_max_pagination_pages(mut self, max_pages: usize) -> Self {
        self.max_pagination_pages = max_pages.max(1);
        self
    }

    /// Configures the ADR 0016 [`TrustedActorPolicy`] used when verifying `fabrica:trace` anchors
    /// on cross-referenced pull requests.
    #[must_use]
    pub fn with_trusted_actor_policy(mut self, policy: TrustedActorPolicy) -> Self {
        self.trusted_actor_policy = policy;
        self
    }

    /// Registers the authoritative central Backlog Issue number for `repo` so `fabrica:trace`
    /// verification rejects traces targeting the Backlog Issue (ADR 0016 Section 1).
    #[must_use]
    pub fn with_backlog_issue(self, repo: impl Into<String>, issue_number: u64) -> Self {
        if issue_number > 0
            && let Ok(mut map) = self.backlog_issues.write()
        {
            map.insert(repo.into().trim().to_ascii_lowercase(), issue_number);
        }
        self
    }

    fn record_backlog_issue_if_labeled(&self, repo: &str, snapshot: &GitHubIssueSnapshot) {
        if snapshot.number > 0
            && snapshot
                .labels
                .iter()
                .any(|l| l.eq_ignore_ascii_case("fabrica:backlog"))
            && let Ok(mut map) = self.backlog_issues.write()
        {
            map.entry(repo.trim().to_ascii_lowercase())
                .or_insert(snapshot.number);
        }
    }

    fn backlog_issue_for(&self, repo: &str) -> Option<u64> {
        self.backlog_issues
            .read()
            .ok()
            .and_then(|map| map.get(&repo.trim().to_ascii_lowercase()).copied())
    }

    /// Overrides the HTTP connect and per-request timeouts (primarily for tests or deployments).
    pub fn with_timeouts(
        mut self,
        connect_timeout: StdDuration,
        request_timeout: StdDuration,
    ) -> Result<Self, GitHubTimelineClientError> {
        let redactor = self.redactor_snapshot();
        self.http = build_timeline_http_client(connect_timeout, request_timeout, &redactor)?;
        Ok(self)
    }

    async fn evict_cached_token(&self, repo: &str, failed_token: &SecretString) {
        if !matches!(
            self.credential_source,
            TimelineCredentialSource::GitHubApp { .. }
        ) {
            return;
        }
        let mut cache = self.cached_tokens.lock().await;
        if let Some(cached) = cache.get(repo)
            && cached.token.expose() == failed_token.expose()
        {
            cache.remove(repo);
        }
    }

    fn redactor_snapshot(&self) -> SecretRedactor {
        self.redactor
            .read()
            .map_or_else(|e| e.into_inner().clone(), |r| r.clone())
    }

    async fn resolve_token(&self, repo: &str) -> Result<SecretString, GitHubTimelineClientError> {
        match &self.credential_source {
            TimelineCredentialSource::ReadOnlyToken(token) => Ok(token.clone()),
            TimelineCredentialSource::GitHubApp { app_id, key_file } => {
                let mut cache = self.cached_tokens.lock().await;
                let now = Utc::now();
                let margin = Duration::seconds(TOKEN_REFRESH_MARGIN_SECS);
                if let Some(cached) = cache.get(repo)
                    && cached.expires_at > now + margin
                {
                    return Ok(cached.token.clone());
                }

                let redactor = self.redactor_snapshot();
                let minted = mint_read_only_installation_token_with_base_url(
                    &self.api_base_url,
                    app_id,
                    key_file,
                    repo,
                    &redactor,
                )
                .await
                .map_err(|e| GitHubTimelineClientError::Auth(redactor.redact(&e.to_string())))?;

                if let Ok(mut guard) = self.redactor.write() {
                    guard.register(&minted.token);
                }

                let expires_at = minted
                    .expires_at
                    .unwrap_or_else(|| now + Duration::minutes(55));
                let token = minted.token.clone();
                cache.insert(
                    repo.to_string(),
                    CachedRepoToken {
                        token: minted.token,
                        expires_at,
                    },
                );
                Ok(token)
            }
        }
    }

    async fn send_request(
        &self,
        repo: &str,
        url: &str,
        request: TimelineRequest<'_>,
    ) -> Result<RawConditionalFetch, GitHubTimelineClientError> {
        let can_retry_auth = matches!(
            self.credential_source,
            TimelineCredentialSource::GitHubApp { .. }
        );
        let max_attempts = if can_retry_auth { 2 } else { 1 };

        for attempt in 0..max_attempts {
            let token = self.resolve_token(repo).await?;
            let redactor = self.redactor_snapshot();

            let req = match request {
                TimelineRequest::Get(etag) => {
                    let req = self.http.get(url);
                    if let Some(tag) = etag.map(str::trim).filter(|t| !t.is_empty()) {
                        req.header(IF_NONE_MATCH, tag)
                    } else {
                        req
                    }
                }
                TimelineRequest::Graphql(payload) => self.http.post(url).json(payload),
            };

            let resp = req
                .header(ACCEPT, "application/vnd.github+json")
                .header(GITHUB_API_VERSION_HEADER, GITHUB_API_VERSION)
                .header(AUTHORIZATION, format!("Bearer {}", token.expose()))
                .send()
                .await
                .map_err(|e| GitHubTimelineClientError::Request(redactor.redact(&e.to_string())))?;

            let status = resp.status();
            if status == StatusCode::NOT_MODIFIED {
                let link = combine_link_headers(resp.headers())?;
                return Ok(RawConditionalFetch::NotModified { link });
            }

            let server_date = resp
                .headers()
                .get(DATE)
                .and_then(|v| v.to_str().ok())
                .and_then(parse_http_date);
            let response_etag = resp
                .headers()
                .get(ETAG)
                .and_then(|v| v.to_str().ok())
                .map(ToOwned::to_owned);
            let link_result = combine_link_headers(resp.headers());
            let rate_limit_remaining = resp
                .headers()
                .get("x-ratelimit-remaining")
                .and_then(|v| v.to_str().ok())
                .map(ToOwned::to_owned);
            let retry_after = resp
                .headers()
                .get(RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .map(ToOwned::to_owned);

            let body = resp
                .text()
                .await
                .map_err(|e| GitHubTimelineClientError::Request(redactor.redact(&e.to_string())))?;

            if !status.is_success() {
                let redacted_body = redactor.redact(body.trim());
                let method = match request {
                    TimelineRequest::Get(_) => "GET",
                    TimelineRequest::Graphql(_) => "POST",
                };
                let detail = format!("{method} {url} returned HTTP {status}: {redacted_body}");

                if status == StatusCode::TOO_MANY_REQUESTS {
                    return Err(GitHubTimelineClientError::RateLimited(detail));
                }
                if status == StatusCode::FORBIDDEN {
                    if rate_limit_remaining.as_deref() == Some("0")
                        || retry_after.is_some()
                        || is_rate_limit_message(&body)
                    {
                        return Err(GitHubTimelineClientError::RateLimited(detail));
                    }
                    return Err(GitHubTimelineClientError::Auth(detail));
                }
                if status == StatusCode::UNAUTHORIZED {
                    if can_retry_auth {
                        self.evict_cached_token(repo, &token).await;
                        if attempt + 1 < max_attempts {
                            continue;
                        }
                    }
                    return Err(GitHubTimelineClientError::Auth(detail));
                }
                if status == StatusCode::NOT_FOUND || status == StatusCode::GONE {
                    return Ok(RawConditionalFetch::NotFound { detail });
                }
                return Err(GitHubTimelineClientError::Request(detail));
            }

            if status != StatusCode::OK {
                return Err(GitHubTimelineClientError::Request(format!(
                    "expected a complete HTTP 200 response, got {status}"
                )));
            }
            let link = link_result?;
            return Ok(RawConditionalFetch::Modified {
                page: RawPage {
                    body,
                    link,
                    server_date,
                },
                etag: response_etag,
            });
        }

        unreachable!("max_attempts is always >= 1")
    }

    async fn get_conditional_raw(
        &self,
        repo: &str,
        url: &str,
        etag: Option<&str>,
    ) -> Result<RawConditionalPage, GitHubTimelineClientError> {
        match self
            .send_request(repo, url, TimelineRequest::Get(etag))
            .await?
        {
            RawConditionalFetch::NotModified { link } => {
                Ok(RawConditionalPage::NotModified { link })
            }
            RawConditionalFetch::Modified { page, etag } => {
                Ok(RawConditionalPage::Modified { page, etag })
            }
            RawConditionalFetch::NotFound { detail } => {
                Err(GitHubTimelineClientError::Request(detail))
            }
        }
    }

    async fn get_paginated<T>(
        &self,
        repo: &str,
        initial_url: &str,
        etag: Option<&str>,
    ) -> Result<ConditionalResponse<Paginated<T>>, GitHubTimelineClientError>
    where
        T: serde::de::DeserializeOwned,
    {
        let redactor = self.redactor_snapshot();
        let per_page = requested_per_page(initial_url);
        let mut initial = Url::parse(initial_url)
            .map_err(|e| GitHubTimelineClientError::Request(e.to_string()))?;
        initial.set_fragment(None);

        let mut visited_urls = HashSet::new();
        visited_urls.insert(initial.to_string());

        let started = Utc::now().trunc_subsecs(0);
        let first = self.get_conditional_raw(repo, initial_url, etag).await?;
        let (first_page, first_etag) = match first {
            RawConditionalPage::NotModified { link } => {
                let next_on_304 = match link.as_deref() {
                    Some(header) => {
                        parse_next_link_url(header, &self.api_base_url).map_err(|e| {
                            GitHubTimelineClientError::Request(redactor.redact(&e.to_string()))
                        })?
                    }
                    None => None,
                };
                if next_on_304.is_none() {
                    return Ok(ConditionalResponse::NotModified);
                }
                // A 304 Not Modified carrying `Link: ...; rel="next"` indicates that a full page 1
                // now spills onto page 2+ while page 1's ETag stayed unchanged. Re-fetch page 1
                // uncached so the caller receives the full collection and evicts the stale ETag.
                match self.get_conditional_raw(repo, initial_url, None).await? {
                    RawConditionalPage::NotModified { .. } => {
                        return Err(GitHubTimelineClientError::Request(
                            "unexpected HTTP 304 Not Modified on uncached pagination re-fetch"
                                .to_string(),
                        ));
                    }
                    RawConditionalPage::Modified { page, etag } => (page, etag),
                }
            }
            RawConditionalPage::Modified { page, etag } => (page, etag),
        };

        let mut items: Vec<T> = serde_json::from_str(&first_page.body)
            .map_err(|e| GitHubTimelineClientError::Request(redactor.redact(&e.to_string())))?;
        let first_page_len = items.len();
        // Never advance coverage to the last page's time or past the start
        // of the read. Without the server clock we only have observations.
        let mut before = first_page.server_date.map(|date| date.min(started));
        let mut last_page_len = first_page_len;
        let mut next_url = match first_page.link.as_deref() {
            Some(header) => parse_next_link_url(header, &self.api_base_url)
                .map_err(|e| GitHubTimelineClientError::Request(redactor.redact(&e.to_string())))?,
            None => None,
        };
        let is_multi_page = next_url.is_some();

        for page_index in 0..self.max_pagination_pages {
            let Some(next) = next_url.take() else {
                // Only return page 1's ETag for strictly partial single-page responses
                // (`first_page_len < per_page`); full-page (`>= per_page`) and multi-page
                // responses suppress ETag so newly appended items on page 2+ are never masked
                // by a page-1 304 Not Modified.
                let etag = if is_multi_page || first_page_len >= per_page {
                    None
                } else {
                    first_etag
                };
                // A full terminal page is ambiguous if the next link was lost.
                let value = Paginated {
                    items,
                    before: before.filter(|_| last_page_len < per_page),
                };
                return Ok(ConditionalResponse::Modified { value, etag });
            };

            let mut next_page =
                Url::parse(&next).map_err(|e| GitHubTimelineClientError::Request(e.to_string()))?;
            let mut pages = next_page.query_pairs().filter(|(name, _)| name == "page");
            let sequential = pages
                .next()
                .and_then(|(_, value)| value.parse::<usize>().ok())
                == Some(page_index + 2)
                && pages.next().is_none();
            if initial.path().ends_with("/issues") || initial.path().ends_with("/comments") {
                if !sequential {
                    return Err(GitHubTimelineClientError::Request(
                        "incomplete issue sweep pagination".into(),
                    ));
                }
                // Only the page changes. Keep the original repository, since and sort
                // even when GitHub spells the next link with a numeric repository ID.
                next_page.clone_from(&initial);
                next_page
                    .query_pairs_mut()
                    .append_pair("page", &(page_index + 2).to_string());
            }
            if initial.path().ends_with("/timeline") && next_page.path() != initial.path() {
                // GitHub may spell the repository as /repositories/{id} in Link.
                // Keep the original slug rather than trusting an unverified ID.
                let alias = next_page
                    .path()
                    .rsplit_once("/repositories/")
                    .and_then(|(_, path)| path.split_once("/issues/"));
                if !alias.is_some_and(|(id, thread)| {
                    id.parse::<NonZeroU64>().is_ok()
                        && initial
                            .path()
                            .rsplit_once("/issues/")
                            .is_some_and(|(_, expected)| thread == expected)
                }) {
                    return Err(GitHubTimelineClientError::Request(
                        "pagination link changed the requested timeline".into(),
                    ));
                }
                next_page.set_path(initial.path());
            }
            let next = next_page.as_str();
            if !visited_urls.insert(next.to_owned()) {
                return Err(GitHubTimelineClientError::Request(redactor.redact(
                    &format!("pagination loop detected: repeated next URL '{next}'"),
                )));
            }

            if page_index + 1 >= self.max_pagination_pages {
                return Err(GitHubTimelineClientError::Request(redactor.redact(
                    &format!(
                        "pagination safety limit of {} pages exceeded for '{initial_url}'",
                        self.max_pagination_pages
                    ),
                )));
            }

            if !sequential
                || requested_per_page(next) != per_page
                || next_page
                    .query_pairs()
                    .any(|(key, _)| !matches!(key.as_ref(), "page" | "per_page"))
            {
                before = None;
            }
            let page = match self.get_conditional_raw(repo, next, None).await? {
                RawConditionalPage::NotModified { .. } => {
                    return Err(GitHubTimelineClientError::Request(redactor.redact(
                        &format!(
                            "unexpected HTTP 304 Not Modified on uncached pagination page '{next}'"
                        ),
                    )));
                }
                RawConditionalPage::Modified { page, .. } => page,
            };
            let mut page_items: Vec<T> = serde_json::from_str(&page.body)
                .map_err(|e| GitHubTimelineClientError::Request(redactor.redact(&e.to_string())))?;
            last_page_len = page_items.len();
            items.append(&mut page_items);
            next_url = match page.link.as_deref() {
                Some(header) => parse_next_link_url(header, &self.api_base_url).map_err(|e| {
                    GitHubTimelineClientError::Request(redactor.redact(&e.to_string()))
                })?,
                None => None,
            };
        }

        Err(GitHubTimelineClientError::Request(redactor.redact(
            &format!(
                "pagination safety limit of {} pages exceeded for '{initial_url}'",
                self.max_pagination_pages
            ),
        )))
    }
}

enum TimelineRequest<'a> {
    Get(Option<&'a str>),
    Graphql(&'a serde_json::Value),
}

enum RawConditionalFetch {
    NotModified { link: Option<String> },
    Modified { page: RawPage, etag: Option<String> },
    NotFound { detail: String },
}

enum RawConditionalPage {
    NotModified { link: Option<String> },
    Modified { page: RawPage, etag: Option<String> },
}

struct RawPage {
    body: String,
    link: Option<String>,
    server_date: Option<DateTime<Utc>>,
}

struct Paginated<T> {
    items: Vec<T>,
    before: Option<DateTime<Utc>>,
}

fn combine_link_headers(headers: &HeaderMap) -> Result<Option<String>, GitHubTimelineClientError> {
    let mut combined = String::new();
    for value in headers.get_all(LINK) {
        let raw = value.to_str().map_err(|e| {
            GitHubTimelineClientError::Request(format!("invalid Link header value: {e}"))
        })?;
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !combined.is_empty() {
            combined.push_str(", ");
        }
        combined.push_str(trimmed);
    }
    if combined.is_empty() {
        Ok(None)
    } else {
        Ok(Some(combined))
    }
}

fn validate_repo_slug(repo: &str) -> Result<(&str, &str), GitHubTimelineClientError> {
    let trimmed = repo.trim();
    let Some((owner, name)) = trimmed.split_once('/') else {
        return Err(GitHubTimelineClientError::Request(format!(
            "invalid repository identifier '{repo}' (expected <owner>/<name>)"
        )));
    };
    let valid_segment = |s: &str| {
        !s.is_empty()
            && !s.contains('/')
            && !s.contains("..")
            && !s.contains('?')
            && !s.contains('#')
            && !s.chars().any(char::is_whitespace)
    };
    if !valid_segment(owner) || !valid_segment(name) {
        return Err(GitHubTimelineClientError::Request(format!(
            "invalid repository identifier '{repo}' (expected <owner>/<name>)"
        )));
    }
    Ok((owner, name))
}

#[derive(Debug, Deserialize)]
struct ApiActor {
    login: String,
}

#[derive(Debug, Deserialize)]
struct ApiLabel {
    name: String,
}

#[derive(Debug, Deserialize)]
struct ApiIssueResponse {
    number: u64,
    state: String,
    #[serde(default)]
    state_reason: Option<String>,
    #[serde(default)]
    labels: Vec<ApiLabel>,
    created_at: DateTime<Utc>,
    #[serde(default)]
    closed_at: Option<DateTime<Utc>>,
    updated_at: DateTime<Utc>,
    #[serde(default)]
    pull_request: Option<serde_json::Value>,
}

impl From<ApiIssueResponse> for GitHubIssueSnapshot {
    fn from(raw: ApiIssueResponse) -> Self {
        Self {
            number: raw.number,
            state: raw.state,
            state_reason: raw.state_reason,
            labels: raw.labels.into_iter().map(|l| l.name).collect(),
            created_at: raw.created_at,
            closed_at: raw.closed_at,
            updated_at: raw.updated_at,
        }
    }
}

#[derive(Debug, Deserialize)]
struct ApiPrResponse {
    number: u64,
    state: String,
    created_at: DateTime<Utc>,
    #[serde(default)]
    merged_at: Option<DateTime<Utc>>,
    #[serde(default)]
    merged_by: Option<ApiActor>,
    #[serde(default)]
    merge_commit_sha: Option<String>,
    #[serde(default)]
    closed_at: Option<DateTime<Utc>>,
    updated_at: DateTime<Utc>,
}

impl From<ApiPrResponse> for GitHubPrSnapshot {
    fn from(raw: ApiPrResponse) -> Self {
        Self {
            number: raw.number,
            state: raw.state,
            created_at: raw.created_at,
            merged_at: raw.merged_at,
            merged_by: raw.merged_by.map(|a| a.login),
            merge_commit_sha: raw.merge_commit_sha,
            closed_at: raw.closed_at,
            updated_at: raw.updated_at,
        }
    }
}

#[derive(Debug, Deserialize)]
struct ApiTimelineSourceRepo {
    #[serde(default)]
    full_name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ApiTimelineSourceIssue {
    number: u64,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    pull_request: Option<serde_json::Value>,
    #[serde(default)]
    repository: Option<ApiTimelineSourceRepo>,
}

impl ApiTimelineSourceIssue {
    fn repo_name(&self) -> Option<&str> {
        self.repository
            .as_ref()?
            .full_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    fn is_same_repo(&self, repo: &str) -> bool {
        self.repo_name()
            .is_some_and(|full| full.eq_ignore_ascii_case(repo.trim()))
    }
}

#[derive(Debug, Deserialize)]
struct ApiTimelineSource {
    #[serde(default)]
    issue: Option<ApiTimelineSourceIssue>,
}

#[derive(Debug, Deserialize)]
struct ApiTimelineCommitter {
    #[serde(default)]
    date: Option<DateTime<Utc>>,
}

#[derive(Debug, Deserialize)]
struct ApiTimelineEvent {
    #[serde(default)]
    id: Option<u64>,
    #[serde(default)]
    node_id: Option<String>,
    #[serde(default)]
    event: Option<String>,
    #[serde(default)]
    actor: Option<ApiActor>,
    user: Option<ApiActor>,
    state: Option<String>,
    #[serde(default)]
    label: Option<ApiLabel>,
    #[serde(default)]
    commit_id: Option<String>,
    #[serde(default)]
    state_reason: Option<String>,
    #[serde(default)]
    created_at: Option<DateTime<Utc>>,
    #[serde(default)]
    submitted_at: Option<DateTime<Utc>>,
    #[serde(default)]
    committer: Option<ApiTimelineCommitter>,
    #[serde(default)]
    source: Option<ApiTimelineSource>,
}

impl ApiTimelineEvent {
    fn is_unprojected_pr_activity(&self) -> bool {
        let kind = self.event.as_deref().unwrap_or_default().trim();
        matches!(kind, "line-commented" | "commit-commented")
            || (kind.eq_ignore_ascii_case("reviewed")
                && self.state.as_deref().is_some_and(|state| {
                    state.eq_ignore_ascii_case("dismissed") || state.eq_ignore_ascii_case("pending")
                }))
    }

    fn missing_pr_repository(&self) -> bool {
        self.source
            .as_ref()
            .and_then(|s| s.issue.as_ref())
            .is_some_and(|issue| issue.pull_request.is_some() && issue.repo_name().is_none())
    }

    fn has_transition_evidence(&self) -> bool {
        let kind = self.event.as_deref().unwrap_or_default().trim();
        match kind {
            "labeled" | "unlabeled"
                if self.label.as_ref().is_none_or(|l| l.name.trim().is_empty()) =>
            {
                false
            }
            "labeled" | "unlabeled" | "closed" | "reopened" => {
                self.created_at.is_some()
                    && (self.id.is_some_and(|id| id > 0)
                        || self
                            .node_id
                            .as_deref()
                            .is_some_and(|id| !id.trim().is_empty()))
            }
            _ => true,
        }
    }

    fn submitted_review(self, repo: &str, pr: u64) -> Option<StoredGitHubTimelineEvent> {
        let state = ReviewState::from_github(self.state.as_deref()?)?;
        let change = TimelineChange::Reviewed {
            review_id: NonZeroU64::new(self.id?)?,
            state,
        };
        Some(StoredGitHubTimelineEvent {
            repo: repo.to_owned(),
            entity_type: "pr".into(),
            entity_number: pr,
            github_event_id: change.stable_id()?,
            event_type: "reviewed".into(),
            actor: Some(
                self.user
                    .map(|user| user.login)
                    .filter(|s| !s.trim().is_empty())?,
            ),
            label_name: None,
            pr_number: Some(pr),
            merge_commit_sha: None,
            state_reason: Some(state.as_str().into()),
            occurred_at: self.submitted_at?,
        })
    }

    fn cross_referenced_pr(&self, repo: &str) -> Option<&ApiTimelineSourceIssue> {
        let issue = self.source.as_ref()?.issue.as_ref()?;
        (self
            .event
            .as_deref()?
            .trim()
            .eq_ignore_ascii_case("cross-referenced")
            && issue.pull_request.is_some()
            && issue.is_same_repo(repo))
        .then_some(issue)
    }
}

#[derive(Debug)]
struct TimelinePrProvenance {
    closing_issues: Option<Vec<u64>>,
    trace: Option<TimelineTraceProvenance>,
    missing_trace: bool,
}

#[derive(Debug)]
struct TimelineTraceProvenance {
    is_fork: bool,
    author: MarkerActor,
}

#[derive(Debug, Deserialize)]
struct ApiPrProvenanceUser {
    login: String,
    #[serde(default, rename = "type")]
    user_type: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ApiPrRef {
    #[serde(default)]
    repo: Option<ApiTimelineSourceRepo>,
}

#[derive(Debug, Deserialize)]
struct ApiPrProvenanceResponse {
    #[serde(default)]
    user: Option<ApiPrProvenanceUser>,
    #[serde(default)]
    head: Option<ApiPrRef>,
    #[serde(default)]
    base: Option<ApiPrRef>,
}

#[derive(Debug, Deserialize)]
struct ApiCollaboratorPermission {
    #[serde(default)]
    permission: String,
}

fn parse_actor_user_type(raw: Option<&str>) -> Option<ActorUserType> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(ActorUserType::from_github_str(trimmed))
}

fn parse_collaborator_permission(raw: &str) -> Option<CollaboratorPermission> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "admin" => Some(CollaboratorPermission::Admin),
        "maintain" => Some(CollaboratorPermission::Maintain),
        "write" => Some(CollaboratorPermission::Write),
        "triage" => Some(CollaboratorPermission::Triage),
        "read" => Some(CollaboratorPermission::Read),
        "none" => Some(CollaboratorPermission::None),
        _ => None,
    }
}

impl HttpGitHubTimelineClient {
    async fn graphql_page(
        &self,
        repo: &str,
        payload: &serde_json::Value,
    ) -> Result<RawPage, GitHubTimelineClientError> {
        let base = self.api_base_url.trim_end_matches('/');
        let url = match base.strip_suffix("/api/v3") {
            Some(host) => format!("{host}/api/graphql"),
            None => format!("{base}/graphql"),
        };
        match self
            .send_request(repo, &url, TimelineRequest::Graphql(payload))
            .await?
        {
            RawConditionalFetch::Modified { page, .. } => Ok(page),
            RawConditionalFetch::NotFound { detail } => {
                Err(GitHubTimelineClientError::Request(detail))
            }
            RawConditionalFetch::NotModified { .. } => Err(GitHubTimelineClientError::Request(
                "unexpected HTTP 304 on uncached GraphQL query".into(),
            )),
        }
    }

    async fn query_graphql(
        &self,
        repo: &str,
        payload: &serde_json::Value,
    ) -> Result<GraphqlResponse, GitHubTimelineClientError> {
        let page = self.graphql_page(repo, payload).await?;
        serde_json::from_str(&page.body).map_err(|e| {
            GitHubTimelineClientError::Request(self.redactor_snapshot().redact(&e.to_string()))
        })
    }

    async fn fetch_pr_provenance(
        &self,
        repo: &str,
        owner: &str,
        name: &str,
        issue_number: u64,
        events: &[ApiTimelineEvent],
    ) -> Result<HashMap<u64, TimelinePrProvenance>, GitHubTimelineClientError> {
        let mut candidates = BTreeMap::<u64, Vec<&str>>::new();
        for pr in events.iter().filter_map(|ev| ev.cross_referenced_pr(repo)) {
            if pr.number == issue_number {
                continue;
            }
            let traces = candidates.entry(pr.number).or_default();
            if let Some(body) = pr.body.as_deref().filter(|body| body.contains("fabrica:")) {
                traces.push(body);
            }
        }
        let numbers: Vec<_> = candidates.keys().copied().collect();
        let results = read_closing_issues(repo.trim(), &numbers, |payload| async move {
            match self.query_graphql(repo, &payload).await {
                Err(err @ GitHubTimelineClientError::RateLimited(_)) => Err(err),
                Ok(batch) if batch.is_rate_limited() => {
                    Err(GitHubTimelineClientError::RateLimited(
                        "GraphQL closingIssuesReferences query returned RATE_LIMITED".into(),
                    ))
                }
                Ok(batch) => Ok(Some(batch)),
                Err(_) => Ok(None),
            }
        })
        .await?;
        let mut provenance = HashMap::with_capacity(numbers.len());
        for ((number, traces), result) in candidates.into_iter().zip(results) {
            let closing_issues = result.ok();
            // Skip REST fork and author checks when the closing link already suffices.
            let needs_trace = traces.iter().any(|body| {
                !closing_issues.as_ref().map_or_else(
                    || pr_body_links_issue_authoritatively(body, repo, issue_number, None),
                    |issues| issues.contains(&issue_number),
                )
            });
            let trace = if needs_trace {
                self.fetch_trace_provenance(repo, owner, name, number)
                    .await?
            } else {
                None
            };
            provenance.insert(
                number,
                TimelinePrProvenance {
                    closing_issues,
                    missing_trace: needs_trace && trace.is_none(),
                    trace,
                },
            );
        }
        Ok(provenance)
    }

    async fn fetch_trace_provenance(
        &self,
        repo: &str,
        owner: &str,
        name: &str,
        pr_number: u64,
    ) -> Result<Option<TimelineTraceProvenance>, GitHubTimelineClientError> {
        let url = format!(
            "{}/repos/{owner}/{name}/pulls/{pr_number}",
            self.api_base_url.trim_end_matches('/')
        );
        let redactor = self.redactor_snapshot();
        let page = match self
            .send_request(repo, &url, TimelineRequest::Get(None))
            .await?
        {
            RawConditionalFetch::NotFound { .. } => return Ok(None),
            RawConditionalFetch::NotModified { .. } => {
                return Err(GitHubTimelineClientError::Request(
                    "unexpected HTTP 304 Not Modified on uncached PR provenance lookup".to_string(),
                ));
            }
            RawConditionalFetch::Modified { page, .. } => page,
        };
        let parsed: ApiPrProvenanceResponse = serde_json::from_str(&page.body)
            .map_err(|e| GitHubTimelineClientError::Request(redactor.redact(&e.to_string())))?;

        let Some(head) = parsed.head else {
            return Ok(None);
        };
        let Some(base_full) = parsed.base.and_then(|b| b.repo).and_then(|r| r.full_name) else {
            return Ok(None);
        };
        let base_trimmed = base_full.trim();
        if base_trimmed.is_empty() {
            return Ok(None);
        }
        let is_fork = match head.repo {
            // Deleted fork repositories serialize as `head.repo: null`; treat as fork fail-closed.
            None => true,
            Some(head_repo) => {
                let Some(head_full) = head_repo.full_name else {
                    return Ok(None);
                };
                let head_trimmed = head_full.trim();
                if head_trimmed.is_empty() {
                    return Ok(None);
                }
                !head_trimmed.eq_ignore_ascii_case(base_trimmed)
                    || !head_trimmed.eq_ignore_ascii_case(repo.trim())
            }
        };

        let mut author = match parsed.user {
            Some(u) => {
                let mut actor = MarkerActor::new(u.login);
                if let Some(user_type) = parse_actor_user_type(u.user_type.as_deref()) {
                    actor = actor.with_user_type(user_type);
                }
                actor
            }
            None => MarkerActor::new(""),
        };

        if is_fork
            && !self.trusted_actor_policy.is_in_trusted_pool(&author.login)
            && author.is_explicit_non_bot_user()
            && let Some(perm) = self
                .fetch_collaborator_permission(repo, owner, name, &author.login)
                .await?
        {
            author = author.with_collaborator_permission(perm);
        }

        Ok(Some(TimelineTraceProvenance { is_fork, author }))
    }

    async fn fetch_collaborator_permission(
        &self,
        repo: &str,
        owner: &str,
        name: &str,
        login: &str,
    ) -> Result<Option<CollaboratorPermission>, GitHubTimelineClientError> {
        let trimmed = login.trim().trim_start_matches('@');
        if trimmed.is_empty() || trimmed.contains('/') || trimmed.contains("..") {
            return Ok(None);
        }
        let redactor = self.redactor_snapshot();
        let mut url = Url::parse(&format!(
            "{}/repos/{owner}/{name}/collaborators",
            self.api_base_url.trim_end_matches('/')
        ))
        .map_err(|e| GitHubTimelineClientError::Request(redactor.redact(&e.to_string())))?;
        {
            let Ok(mut segments) = url.path_segments_mut() else {
                return Err(GitHubTimelineClientError::Request(
                    "invalid collaborator permission base URL".to_string(),
                ));
            };
            segments.push(trimmed);
            segments.push("permission");
        }
        let page = match self
            .send_request(repo, url.as_str(), TimelineRequest::Get(None))
            .await?
        {
            RawConditionalFetch::NotFound { .. } => return Ok(None),
            RawConditionalFetch::NotModified { .. } => {
                return Err(GitHubTimelineClientError::Request(
                    "unexpected HTTP 304 Not Modified on uncached collaborator permission lookup"
                        .to_string(),
                ));
            }
            RawConditionalFetch::Modified { page, .. } => page,
        };
        let parsed: ApiCollaboratorPermission = serde_json::from_str(&page.body)
            .map_err(|e| GitHubTimelineClientError::Request(redactor.redact(&e.to_string())))?;
        Ok(parse_collaborator_permission(&parsed.permission))
    }
}

fn normalize_timeline_event(
    repo: &str,
    target: GitHubTimelineTarget,
    raw: ApiTimelineEvent,
    provenance: Option<&TimelinePrProvenance>,
    backlog_issue: Option<u64>,
    policy: &TrustedActorPolicy,
) -> Option<(StoredGitHubTimelineEvent, Option<LegacyTimelineLink>)> {
    let event_type = raw.event.as_deref()?.trim().to_string();
    if event_type.is_empty() {
        return None;
    }
    if event_type.eq_ignore_ascii_case("reviewed") {
        let GitHubTimelineTarget::Pr(pr) = target else {
            return None;
        };
        return Some((raw.submitted_review(repo, pr)?, None));
    }
    let issue_number = target.number();
    let cross_reference = match target {
        GitHubTimelineTarget::Issue(_) => raw.cross_referenced_pr(repo).map(|pr| pr.number),
        GitHubTimelineTarget::Pr(_) => None,
    };

    let occurred_at = raw
        .created_at
        .or(raw.submitted_at)
        .or_else(|| raw.committer.and_then(|c| c.date))?;

    let actor = raw.actor.map(|a| a.login);
    let label_name = raw.label.map(|l| l.name);
    let source_pr = raw
        .source
        .and_then(|s| s.issue)
        .filter(|i| i.pull_request.is_some() && i.is_same_repo(repo) && i.number != issue_number);
    let (event_type, pr_number) = if let GitHubTimelineTarget::Pr(pr) = target {
        (event_type, Some(pr))
    } else if event_type.eq_ignore_ascii_case("connected") {
        (event_type, source_pr.map(|i| i.number))
    } else if cross_reference.is_some() {
        let verified_pr = source_pr
            .filter(|i| {
                let closing_issues = provenance.and_then(|p| p.closing_issues.as_deref());
                let trace_ctx = provenance.and_then(|p| p.trace.as_ref()).map(|trace| {
                    TraceVerificationContext {
                        repo,
                        backlog_issue,
                        closing_issues,
                        is_fork: trace.is_fork,
                        pr_author: &trace.author,
                    }
                });
                if trace_ctx.is_none()
                    && let Some(issues) = closing_issues
                {
                    return issues.contains(&issue_number);
                }
                pr_body_links_issue_authoritatively(
                    i.body.as_deref().unwrap_or_default(),
                    repo,
                    issue_number,
                    trace_ctx.as_ref().map(|ctx| (ctx, policy)),
                )
            })
            .map(|i| i.number);
        if let Some(pr_num) = verified_pr {
            ("connected".to_string(), Some(pr_num))
        } else {
            (event_type, None)
        }
    } else {
        (event_type, None)
    };
    let merge_commit_sha = raw.commit_id;

    let supplied_id = raw
        .id
        .map(|id| id.to_string())
        .or_else(|| raw.node_id.filter(|n| !n.trim().is_empty()));
    let synthetic_id = |kind: &str| {
        let discriminator = label_name
            .as_deref()
            .or(merge_commit_sha.as_deref())
            .or(actor.as_deref())
            .unwrap_or("-");
        format!(
            "synthetic:{kind}:{}:{discriminator}",
            occurred_at.timestamp_millis()
        )
    };
    let (github_event_id, legacy_link) = match (supplied_id, cross_reference) {
        (Some(id), _) => (id, None),
        (None, Some(source_pr)) => (
            format!(
                "synthetic:cross-referenced:pr:{source_pr}:{}:{}",
                occurred_at.to_rfc3339(),
                actor.as_deref().unwrap_or("-")
            ),
            Some(LegacyTimelineLink {
                github_event_id: synthetic_id("connected"),
                source_pr,
            }),
        ),
        (None, None) => (synthetic_id(&event_type), None),
    };

    Some((
        StoredGitHubTimelineEvent {
            repo: repo.to_string(),
            entity_type: match target {
                GitHubTimelineTarget::Issue(_) => "issue",
                GitHubTimelineTarget::Pr(_) => "pr",
            }
            .into(),
            entity_number: issue_number,
            github_event_id,
            event_type,
            actor,
            label_name,
            pr_number,
            merge_commit_sha,
            state_reason: raw.state_reason,
            occurred_at,
        },
        legacy_link,
    ))
}

impl GitHubTimelineClient for HttpGitHubTimelineClient {
    fn fetch_reversals<'a>(
        &'a self,
        prior: &'a fabrica_core::reversal::ReversalEvidence,
    ) -> BoxFuture<'a, Result<fabrica_core::reversal::ReversalEvidence, GitHubTimelineClientError>>
    {
        Box::pin(self.read_reversals(prior))
    }

    fn fetch_regressions<'a>(
        &'a self,
        merge: &'a VerifiedMerge,
    ) -> BoxFuture<
        'a,
        Result<fabrica_core::regression::RegressionEvidence, GitHubTimelineClientError>,
    > {
        Box::pin(self.read_regressions(merge))
    }

    fn verify_merge<'a>(
        &'a self,
        key: &'a MergeKey,
    ) -> BoxFuture<'a, Result<Option<VerifiedMerge>, GitHubTimelineClientError>> {
        Box::pin(self.read_merge(key))
    }

    fn fetch_merge_ci<'a>(
        &'a self,
        merge: &'a VerifiedMerge,
    ) -> BoxFuture<'a, Result<MergeCi, GitHubTimelineClientError>> {
        Box::pin(self.read_merge_ci(merge))
    }

    fn fetch_timeline<'a>(
        &'a self,
        repo: &'a str,
        target: GitHubTimelineTarget,
        etag: Option<&'a str>,
    ) -> BoxFuture<'a, Result<ConditionalResponse<GitHubTimelineBatch>, GitHubTimelineClientError>>
    {
        Box::pin(async move {
            let (owner, name) = validate_repo_slug(repo)?;
            let issue_number = target.number();
            if issue_number == 0 {
                return Err(GitHubTimelineClientError::Request(
                    "invalid timeline number".into(),
                ));
            }
            let url = format!(
                "{}/repos/{owner}/{name}/issues/{issue_number}/timeline?per_page=100",
                self.api_base_url.trim_end_matches('/')
            );

            match self
                .get_paginated::<ApiTimelineEvent>(repo, &url, etag)
                .await?
            {
                ConditionalResponse::NotModified => Ok(ConditionalResponse::NotModified),
                ConditionalResponse::Modified { value, etag } => {
                    let Paginated { items, before } = value;
                    let backlog_issue = self.backlog_issue_for(repo);
                    let provenance_cache = match target {
                        GitHubTimelineTarget::Issue(_) => {
                            self.fetch_pr_provenance(repo, owner, name, issue_number, &items)
                                .await?
                        }
                        GitHubTimelineTarget::Pr(_) => HashMap::new(),
                    };
                    // A REST 304 would prevent retrying unavailable GraphQL connections.
                    let complete_linkage =
                        !items.iter().any(ApiTimelineEvent::missing_pr_repository)
                            && provenance_cache
                                .values()
                                .all(|p| p.closing_issues.is_some() && !p.missing_trace);
                    let mut batch = GitHubTimelineBatch {
                        events: Vec::with_capacity(items.len()),
                        incomplete_linkage: !complete_linkage,
                        ..Default::default()
                    };
                    let mut reviews = HashSet::new();
                    let mut complete_events = true;
                    for raw in items {
                        if matches!(target, GitHubTimelineTarget::Pr(_))
                            && raw.is_unprojected_pr_activity()
                        {
                            continue;
                        }
                        complete_events &= raw.has_transition_evidence();
                        let provenance = raw
                            .cross_referenced_pr(repo)
                            .and_then(|pr| provenance_cache.get(&pr.number));

                        let Some((ev, legacy)) = normalize_timeline_event(
                            repo,
                            target,
                            raw,
                            provenance,
                            backlog_issue,
                            &self.trusted_actor_policy,
                        ) else {
                            complete_events = false;
                            continue;
                        };
                        if ev.event_type == "reviewed"
                            && !reviews.insert(ev.github_event_id.clone())
                        {
                            continue;
                        }
                        if complete_linkage && let Some(link) = legacy {
                            batch.legacy_links.insert(ev.github_event_id.clone(), link);
                        }
                        batch.events.push(ev);
                    }
                    if !batch.legacy_links.is_empty() {
                        // Duplicates are ambiguous, and a native connection can
                        // still own the former synthetic key.
                        let mut seen = HashSet::new();
                        for event in &batch.events {
                            let id = event.github_event_id.as_str();
                            if !seen.insert(id) {
                                batch.legacy_links.remove(id);
                            }
                        }
                        batch
                            .legacy_links
                            .retain(|_, link| !seen.contains(link.github_event_id.as_str()));
                    }

                    let complete = complete_linkage && complete_events;
                    if complete && backlog_issue != Some(issue_number) {
                        batch.coverage = before.map(|before| GitHubTimelineCoverage {
                            repo: repo.to_owned(),
                            target,
                            before,
                        });
                    }
                    let etag = etag.filter(|_| complete);
                    Ok(ConditionalResponse::Modified { value: batch, etag })
                }
            }
        })
    }

    fn fetch_issue_snapshot<'a>(
        &'a self,
        repo: &'a str,
        issue_number: u64,
        etag: Option<&'a str>,
    ) -> BoxFuture<'a, Result<ConditionalResponse<GitHubIssueSnapshot>, GitHubTimelineClientError>>
    {
        Box::pin(async move {
            let (owner, name) = validate_repo_slug(repo)?;
            let url = format!(
                "{}/repos/{owner}/{name}/issues/{issue_number}",
                self.api_base_url.trim_end_matches('/')
            );
            let redactor = self.redactor_snapshot();

            match self.get_conditional_raw(repo, &url, etag).await? {
                RawConditionalPage::NotModified { .. } => Ok(ConditionalResponse::NotModified),
                RawConditionalPage::Modified { page, etag } => {
                    let parsed: ApiIssueResponse =
                        serde_json::from_str(&page.body).map_err(|e| {
                            GitHubTimelineClientError::Request(redactor.redact(&e.to_string()))
                        })?;
                    let snapshot: GitHubIssueSnapshot = parsed.into();
                    self.record_backlog_issue_if_labeled(repo, &snapshot);
                    Ok(ConditionalResponse::Modified {
                        value: snapshot,
                        etag,
                    })
                }
            }
        })
    }

    fn fetch_pr_snapshot<'a>(
        &'a self,
        repo: &'a str,
        pr_number: u64,
        etag: Option<&'a str>,
    ) -> BoxFuture<'a, Result<ConditionalResponse<GitHubPrSnapshot>, GitHubTimelineClientError>>
    {
        Box::pin(async move {
            let (owner, name) = validate_repo_slug(repo)?;
            let url = format!(
                "{}/repos/{owner}/{name}/pulls/{pr_number}",
                self.api_base_url.trim_end_matches('/')
            );
            let redactor = self.redactor_snapshot();

            match self.get_conditional_raw(repo, &url, etag).await? {
                RawConditionalPage::NotModified { .. } => Ok(ConditionalResponse::NotModified),
                RawConditionalPage::Modified { page, etag } => {
                    let parsed: ApiPrResponse = serde_json::from_str(&page.body).map_err(|e| {
                        GitHubTimelineClientError::Request(redactor.redact(&e.to_string()))
                    })?;
                    Ok(ConditionalResponse::Modified {
                        value: parsed.into(),
                        etag,
                    })
                }
            }
        })
    }

    fn list_recently_updated_issues<'a>(
        &'a self,
        repo: &'a str,
        since: DateTime<Utc>,
        etag: Option<&'a str>,
    ) -> BoxFuture<
        'a,
        Result<ConditionalResponse<Vec<GitHubIssueSnapshot>>, GitHubTimelineClientError>,
    > {
        Box::pin(async move {
            let (owner, name) = validate_repo_slug(repo)?;
            let mut url = Url::parse(&format!(
                "{}/repos/{owner}/{name}/issues",
                self.api_base_url.trim_end_matches('/')
            ))
            .map_err(|e| GitHubTimelineClientError::Request(e.to_string()))?;
            url.query_pairs_mut()
                .append_pair("state", "all")
                .append_pair("sort", "updated")
                .append_pair("direction", "desc")
                .append_pair("since", &since.to_rfc3339())
                .append_pair("per_page", "100");

            match self
                .get_paginated::<ApiIssueResponse>(repo, url.as_str(), etag)
                .await?
            {
                ConditionalResponse::NotModified => Ok(ConditionalResponse::NotModified),
                ConditionalResponse::Modified { value, etag } => {
                    // GitHub's /issues endpoint includes PRs; filter them out.
                    let issues: Vec<GitHubIssueSnapshot> = value
                        .items
                        .into_iter()
                        .filter(|item| item.pull_request.is_none())
                        .map(GitHubIssueSnapshot::from)
                        .collect();
                    for snap in &issues {
                        self.record_backlog_issue_if_labeled(repo, snap);
                    }
                    Ok(ConditionalResponse::Modified {
                        value: issues,
                        etag,
                    })
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    async fn spawn_mock_server<F>(responses: F) -> String
    where
        F: Fn(String) -> String + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handler = Arc::new(responses);

        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let handler = Arc::clone(&handler);
                tokio::spawn(async move {
                    let mut reader = BufReader::new(&mut socket);
                    let mut req = String::new();
                    while !req.ends_with("\r\n\r\n") {
                        if !matches!(reader.read_line(&mut req).await, Ok(n) if n > 0) {
                            return;
                        }
                    }
                    if let Some(len) = req.lines().find_map(|line| {
                        let (key, value) = line.split_once(':')?;
                        key.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().unwrap())
                    }) {
                        let mut body = vec![0; len];
                        reader.read_exact(&mut body).await.unwrap();
                        req.push_str(std::str::from_utf8(&body).unwrap());
                    }
                    let resp = handler(req);
                    let _ = socket.write_all(resp.as_bytes()).await;
                });
            }
        });

        format!("http://{addr}")
    }

    #[tokio::test]
    async fn refresh_closed_pr_covers_only_history_before_page_one_and_keeps_distinct_reviews() {
        let base_url = spawn_mock_server(|req| {
            assert!(req.starts_with("GET /repos/octo/demo/issues/7/timeline?"));
            if req.contains("if-none-match: \"cached\"") {
                return "HTTP/1.1 304 Not Modified\r\nConnection: close\r\n\r\n".into();
            }
            assert!(!req.contains("if-none-match:"));
            let (headers, body) = if req.contains("page=2") {
                (
                    "Date: Fri, 11 Dec 2026 11:05:00 GMT\r\n",
                    r#"[{"event":"reviewed","id":99,"user":{"login":"peer"},"state":"APPROVED","submitted_at":"2026-12-11T09:00:00Z"},
                        {"event":"reviewed","id":100,"user":{"login":"peer"},"state":"COMMENTED","submitted_at":"2026-12-11T09:00:00Z"},
                        {"event":"closed","id":101,"created_at":"2026-12-11T10:00:00Z"}]"#,
                )
            } else {
                (
                    "Date: Fri, 11 Dec 2026 11:00:00 GMT\r\nLink: </repositories/123/issues/7/timeline?per_page=100&page=2>; rel=\"next\"\r\n",
                    r#"[{"event":"reviewed","id":99,"user":{"login":"peer"},"actor":{"login":"other"},"state":"APPROVED","created_at":"2026-12-11T08:00:00Z","submitted_at":"2026-12-11T09:00:00Z","commit_id":"not-a-merge"}]"#,
                )
            };
            format!("HTTP/1.1 200 OK\r\n{headers}Connection: close\r\nContent-Length: {}\r\n\r\n{body}", body.len())
        }).await;
        let client = HttpGitHubTimelineClient::from_read_only_token(
            SecretString::new("github_pat_readonly_timeline"),
            SecretRedactor::new(),
        )
        .unwrap()
        .with_api_base_url(base_url);
        let target = GitHubTimelineTarget::Pr(7);
        let repo = "octo/demo";
        assert_eq!(
            client
                .fetch_timeline(repo, target, Some("\"cached\""))
                .await
                .unwrap(),
            ConditionalResponse::NotModified
        );
        let ConditionalResponse::Modified { value, etag } =
            client.fetch_timeline(repo, target, None).await.unwrap()
        else {
            panic!("expected fresh PR timeline")
        };
        assert_eq!(etag, None);
        let coverage = value.coverage.unwrap();
        assert_eq!(coverage.repo, repo);
        assert_eq!(coverage.target, target);
        assert_eq!(
            coverage.before,
            "2026-12-11T11:00:00Z".parse::<DateTime<Utc>>().unwrap()
        );
        assert_eq!(value.events.len(), 3);
        for event in &value.events {
            assert_eq!(event.entity_type, "pr");
            assert_eq!(event.entity_number, 7);
            assert_eq!(event.pr_number, Some(7));
        }
        assert_eq!(value.events[2].event_type, "closed");
        for (event, (id, state)) in value
            .events
            .iter()
            .zip([("99", "approved"), ("100", "commented")])
        {
            assert_eq!(event.github_event_id, id);
            assert_eq!(event.event_type, "reviewed");
            assert_eq!(
                event.occurred_at,
                "2026-12-11T09:00:00Z".parse::<DateTime<Utc>>().unwrap()
            );
            assert_eq!(event.actor.as_deref(), Some("peer"));
            assert_eq!(event.state_reason.as_deref(), Some(state));
            assert_eq!(event.merge_commit_sha, None);
        }
    }

    #[tokio::test]
    async fn pr_comment_groups_and_non_submission_states_preserve_coverage_and_etag() {
        let base_url = spawn_mock_server(|_| {
            let body = r#"[
                {"event":"line-commented","comments":[{"created_at":"2026-12-11T09:00:00Z"}]},
                {"event":"commit-commented","comments":[{"created_at":"2026-12-11T09:10:00Z"}]},
                {"event":"reviewed","id":1,"user":{"login":"peer"},"state":"dismissed","submitted_at":"2026-12-11T09:20:00Z"},
                {"event":"reviewed","id":2,"user":{"login":"peer"},"state":"PENDING","submitted_at":null},
                {"event":"closed","id":3,"created_at":"2026-12-11T10:00:00Z"}
            ]"#;
            format!("HTTP/1.1 200 OK\r\nDate: Fri, 11 Dec 2026 11:00:00 GMT\r\nETag: \"fresh\"\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}", body.len())
        }).await;
        let client = HttpGitHubTimelineClient::from_read_only_token(
            SecretString::new("github_pat_readonly_timeline"),
            SecretRedactor::new(),
        )
        .unwrap()
        .with_api_base_url(base_url);
        let target = GitHubTimelineTarget::Pr(7);
        let ConditionalResponse::Modified { value, etag } = client
            .fetch_timeline("octo/demo", target, None)
            .await
            .unwrap()
        else {
            panic!("expected PR timeline")
        };
        assert_eq!(value.events.len(), 1);
        assert_eq!(value.events[0].event_type, "closed");
        assert_eq!(value.coverage.map(|c| c.target), Some(target));
        assert_eq!(etag.as_deref(), Some("\"fresh\""));
    }

    #[tokio::test]
    async fn missing_submission_evidence_never_falls_back_to_generic_event_fields() {
        let base_url = spawn_mock_server(|_| {
            let body = r#"[
                {"event":"reviewed","node_id":"node","user":{"login":"peer"},"state":"APPROVED","submitted_at":"2026-12-11T10:00:00Z"},
                {"event":"reviewed","id":0,"user":{"login":"peer"},"state":"APPROVED","submitted_at":"2026-12-11T10:00:00Z"},
                {"event":"reviewed","id":2,"user":{"login":"peer"},"state":"APPROVED","created_at":"2026-12-11T10:00:00Z"},
                {"event":"reviewed","id":3,"actor":{"login":"other"},"state":"APPROVED","submitted_at":"2026-12-11T10:00:00Z"},
                {"event":"reviewed","id":4,"user":{"login":"peer"},"state_reason":"approved","submitted_at":"2026-12-11T10:00:00Z"},
                {"event":"reviewed","id":5,"user":{"login":"peer"},"state":"PENDING","submitted_at":"2026-12-11T10:00:00Z"},
                {"event":"reviewed","id":6,"user":{"login":"peer"},"state":"UNKNOWN","submitted_at":"2026-12-11T10:00:00Z"}
            ]"#;
            format!("HTTP/1.1 200 OK\r\nDate: Fri, 11 Dec 2026 11:00:00 GMT\r\nETag: \"invalid\"\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}", body.len())
        }).await;
        let client = HttpGitHubTimelineClient::from_read_only_token(
            SecretString::new("github_pat_readonly_timeline"),
            SecretRedactor::new(),
        )
        .unwrap()
        .with_api_base_url(base_url);
        let ConditionalResponse::Modified { value, etag } = client
            .fetch_timeline("octo/demo", GitHubTimelineTarget::Pr(7), None)
            .await
            .unwrap()
        else {
            panic!("expected timeline")
        };
        assert_eq!(value.events, []);
        assert!(value.coverage.is_none());
        assert!(etag.is_none());
    }

    #[tokio::test]
    async fn only_complete_issue_reads_with_a_time_boundary_authorize_replacement() {
        let base_url = spawn_mock_server(|req| {
            let date = "Date: Fri, 11 Dec 2026 11:00:00 GMT\r\n";
            let (headers, body) = if req.contains("/issues/1/") {
                (date, "[]")
            } else if req.contains("/issues/2/") {
                ("", "[]")
            } else if req.contains("/issues/3/") {
                (date, r#"[{"event":"closed","id":1}]"#)
            } else if req.contains("/issues/4/") {
                if req.contains("page=3") {
                    (date, "[]")
                } else {
                    ("Date: Fri, 11 Dec 2026 11:00:00 GMT\r\nLink: </repos/octo/demo/issues/4/timeline?per_page=100&page=3>; rel=\"next\"\r\n", "[]")
                }
            } else if req.contains("/issues/5/") {
                (date, r#"[{"event":"cross-referenced","id":1,"created_at":"2026-12-11T10:00:00Z","source":{"issue":{"number":40,"pull_request":{},"body":"Closes #5"}}}]"#)
            } else if req.contains("/repos/other/demo/") {
                (date, r#"[{"event":"closed","id":22,"created_at":"2026-12-11T10:00:00Z"}]"#)
            } else if req.contains("/issues/7/") {
                ("Date: Fri, 11 Dec 2026 11:00:00 GMT\r\nLink: </repos/other/demo/issues/7/timeline?per_page=100&page=2>; rel=\"next\"\r\n", "[]")
            } else if req.contains("page=2") {
                return "HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\nContent-Length: 0\r\n\r\n".into();
            } else {
                ("Date: Fri, 11 Dec 2026 11:00:00 GMT\r\nLink: </repos/octo/demo/issues/6/timeline?per_page=100&page=2>; rel=\"next\"\r\n", "[]")
            };
            format!("HTTP/1.1 200 OK\r\n{headers}Connection: close\r\nContent-Length: {}\r\n\r\n{body}", body.len())
        }).await;
        let client = HttpGitHubTimelineClient::from_read_only_token(
            SecretString::new("github_pat_readonly_timeline"),
            SecretRedactor::new(),
        )
        .unwrap()
        .with_api_base_url(base_url);
        for issue in 1..=5 {
            let ConditionalResponse::Modified { value, etag } = client
                .fetch_issue_timeline("octo/demo", issue, None)
                .await
                .unwrap()
            else {
                panic!("expected timeline")
            };
            assert!(etag.is_none());
            if issue == 5 {
                assert!(value.incomplete_linkage);
                assert_eq!(value.events[0].pr_number, None);
            }
            assert_eq!(
                value.coverage.map(|c| c.target),
                (issue == 1).then_some(GitHubTimelineTarget::Issue(1))
            );
        }
        for issue in [6, 7] {
            assert!(matches!(
                client.fetch_issue_timeline("octo/demo", issue, None).await,
                Err(GitHubTimelineClientError::Request(_))
            ));
        }
    }

    #[tokio::test]
    async fn fetch_issue_timeline_supports_etag_pagination_and_normalization() {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_clone = Arc::clone(&calls);

        let base_url = spawn_mock_server(move |req| {
            if req.starts_with("POST /graphql ") {
                return "HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\nContent-Length: 0\r\n\r\n".to_string();
            }
            let n = calls_clone.fetch_add(1, Ordering::SeqCst);
            assert!(req.contains("authorization: Bearer github_pat_readonly_test_123"));

            if req.contains("if-none-match: W/\"tl-etag-1\"") {
                return "HTTP/1.1 304 Not Modified\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
                    .to_string();
            }

            if req.contains("page=2") {
                let body = r#"[
                    {
                        "id": 2002,
                        "event": "unlabeled",
                        "actor": { "login": "octocat" },
                        "label": { "name": "needs-triage" },
                        "created_at": "2026-12-11T10:15:00Z"
                    },
                    {
                        "node_id": "CE_pr_link",
                        "event": "cross-referenced",
                        "actor": { "login": "agent-a[bot]" },
                        "created_at": "2026-12-11T10:30:00Z",
                        "source": {
                            "issue": {
                                "number": 77,
                                "body": "Implement feature.\n\nCloses #45",
                                "repository": { "full_name": "octo/demo" },
                                "pull_request": { "url": "https://api.github.com/repos/octo/demo/pulls/77" }
                            }
                        }
                    },
                    {
                        "node_id": "CE_incidental_mention",
                        "event": "cross-referenced",
                        "actor": { "login": "agent-b[bot]" },
                        "created_at": "2026-12-11T10:35:00Z",
                        "source": {
                            "issue": {
                                "number": 223,
                                "body": "Mentions #45 as related context.\n\nCloses #21",
                                "repository": { "full_name": "octo/demo" },
                                "pull_request": { "url": "https://api.github.com/repos/octo/demo/pulls/223" }
                            }
                        }
                    }
                ]"#;
                return format!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
            }

            assert_eq!(n, 0);
            let host = req
                .lines()
                .find_map(|l| l.strip_prefix("host: ").or_else(|| l.strip_prefix("Host: ")))
                .unwrap()
                .trim();
            let body = r#"[
                {
                    "id": 2001,
                    "event": "labeled",
                    "actor": { "login": "octocat" },
                    "label": { "name": "needs-triage" },
                    "created_at": "2026-12-11T10:00:00Z"
                }
            ]"#;
            format!(
                "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nETag: W/\"tl-etag-1\"\r\nLink: <http://{host}/repos/octo/demo/issues/45/timeline?per_page=100&page=2>; rel=\"next\"\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
        })
        .await;

        let client = HttpGitHubTimelineClient::from_read_only_token(
            SecretString::new("github_pat_readonly_test_123"),
            SecretRedactor::new(),
        )
        .unwrap()
        .with_api_base_url(base_url);

        let first = client
            .fetch_issue_timeline("octo/demo", 45, None)
            .await
            .unwrap();
        let ConditionalResponse::Modified { value, etag } = first else {
            panic!("expected Modified response");
        };
        // Multi-page timeline omits page 1's ETag so subsequent polls do not miss
        // chronological events appended to later pages.
        assert_eq!(etag, None);
        let value = value.events;
        assert_eq!(value.len(), 4);
        assert_eq!(value[0].github_event_id, "2001");
        assert_eq!(value[0].event_type, "labeled");
        assert_eq!(value[0].label_name.as_deref(), Some("needs-triage"));
        assert_eq!(value[1].github_event_id, "2002");
        assert_eq!(value[1].event_type, "unlabeled");
        assert_eq!(value[2].github_event_id, "CE_pr_link");
        assert_eq!(value[2].event_type, "connected");
        assert_eq!(value[2].pr_number, Some(77));
        assert_eq!(value[3].github_event_id, "CE_incidental_mention");
        assert_eq!(value[3].event_type, "cross-referenced");
        assert_eq!(value[3].pr_number, None);

        // Explicit single-page ETag conditional request still short-circuits on 304.
        let second = client
            .fetch_issue_timeline("octo/demo", 45, Some("W/\"tl-etag-1\""))
            .await
            .unwrap();
        assert_eq!(second, ConditionalResponse::NotModified);
    }

    #[tokio::test]
    async fn issue_sweep_rejects_skipped_pages_before_returning_any_results() {
        let base_url = spawn_mock_server(|req| {
            let link = if req.contains("page=3") {
                ""
            } else {
                "Link: </repos/octo/demo/issues?per_page=100&page=3>; rel=\"next\"\r\n"
            };
            format!("HTTP/1.1 200 OK\r\nConnection: close\r\n{link}Content-Length: 2\r\n\r\n[]")
        })
        .await;
        let client = HttpGitHubTimelineClient::from_read_only_token(
            SecretString::new("ghs_readonly_test_456"),
            SecretRedactor::new(),
        )
        .unwrap()
        .with_api_base_url(base_url);
        assert!(matches!(
            client
                .list_recently_updated_issues("octo/demo", Utc::now(), None)
                .await,
            Err(GitHubTimelineClientError::Request(_))
        ));
    }

    #[tokio::test]
    async fn fetch_pr_snapshot_and_list_recently_updated_issues_filter_prs() {
        let base_url = spawn_mock_server(|req| {
            if req.starts_with("GET /repos/octo/demo/pulls/77 ") {
                let body = r#"{
                    "number": 77,
                    "state": "closed",
                    "created_at": "2026-12-11T10:30:00Z",
                    "merged_at": "2026-12-11T12:00:00Z",
                    "merged_by": { "login": "maintainer" },
                    "merge_commit_sha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                    "closed_at": "2026-12-11T12:00:00Z",
                    "updated_at": "2026-12-11T12:00:00Z"
                }"#;
                return format!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nETag: \"pr-77\"\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
            }

            if req.starts_with("GET /repos/octo/demo/issues?") {
                let body = r#"[
                    {
                        "number": 45,
                        "state": "open",
                        "state_reason": null,
                        "labels": [{ "name": "needs-review" }],
                        "created_at": "2026-12-11T10:00:00Z",
                        "closed_at": null,
                        "updated_at": "2026-12-11T11:00:00Z"
                    },
                    {
                        "number": 77,
                        "state": "closed",
                        "labels": [],
                        "created_at": "2026-12-11T10:30:00Z",
                        "closed_at": "2026-12-11T12:00:00Z",
                        "updated_at": "2026-12-11T12:00:00Z",
                        "pull_request": { "url": "https://api.github.com/repos/octo/demo/pulls/77" }
                    }
                ]"#;
                return format!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nETag: \"issues-list\"\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
            }

            "HTTP/1.1 404 Not Found\r\nConnection: close\r\nContent-Length: 0\r\n\r\n".to_string()
        })
        .await;

        let client = HttpGitHubTimelineClient::from_read_only_token(
            SecretString::new("ghs_readonly_test_456"),
            SecretRedactor::new(),
        )
        .unwrap()
        .with_api_base_url(base_url);

        let ConditionalResponse::Modified { value: pr, etag } = client
            .fetch_pr_snapshot("octo/demo", 77, None)
            .await
            .unwrap()
        else {
            panic!("expected PR snapshot");
        };
        assert_eq!(etag.as_deref(), Some("\"pr-77\""));
        assert_eq!(pr.number, 77);
        assert_eq!(pr.merged_by.as_deref(), Some("maintainer"));
        assert_eq!(
            pr.merge_commit_sha.as_deref(),
            Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        );

        let since = DateTime::parse_from_rfc3339("2026-12-11T09:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let ConditionalResponse::Modified { value: issues, .. } = client
            .list_recently_updated_issues("octo/demo", since, None)
            .await
            .unwrap()
        else {
            panic!("expected issues list");
        };
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].number, 45);
        assert_eq!(issues[0].labels, vec!["needs-review".to_string()]);
    }

    #[tokio::test]
    async fn maps_rate_limit_and_auth_errors_and_rejects_classic_pat() {
        let classic = HttpGitHubTimelineClient::from_read_only_token(
            SecretString::new("ghp_classic_should_fail"),
            SecretRedactor::new(),
        );
        assert!(matches!(classic, Err(GitHubTimelineClientError::Auth(_))));

        let base_url = spawn_mock_server(|req| {
            if req.contains("/issues/1") {
                let body = r#"{"message":"API rate limit exceeded"}"#;
                return format!(
                    "HTTP/1.1 403 Forbidden\r\nConnection: close\r\nX-RateLimit-Remaining: 0\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
            }
            let body = r#"{"message":"Bad credentials"}"#;
            format!(
                "HTTP/1.1 401 Unauthorized\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
        })
        .await;

        let client = HttpGitHubTimelineClient::from_read_only_token(
            SecretString::new("github_pat_readonly_test_789"),
            SecretRedactor::new(),
        )
        .unwrap()
        .with_api_base_url(base_url);

        let rl = client.fetch_issue_snapshot("octo/demo", 1, None).await;
        assert!(matches!(rl, Err(GitHubTimelineClientError::RateLimited(_))));

        let auth = client.fetch_issue_snapshot("octo/demo", 2, None).await;
        assert!(matches!(auth, Err(GitHubTimelineClientError::Auth(_))));
    }

    async fn forbidden_snapshot_error(
        headers: &'static str,
        body: &'static str,
    ) -> GitHubTimelineClientError {
        let base_url = spawn_mock_server(move |_| {
            format!(
                "HTTP/1.1 403 Forbidden\r\nConnection: close\r\n{headers}Content-Length: {}\r\n\r\n{body}",
                body.len()
            )
        })
        .await;
        let client = HttpGitHubTimelineClient::from_read_only_token(
            SecretString::new("github_pat_readonly_test_789"),
            SecretRedactor::new(),
        )
        .unwrap()
        .with_api_base_url(base_url);

        client
            .fetch_issue_snapshot("octo/demo", 1, None)
            .await
            .unwrap_err()
    }

    #[tokio::test]
    async fn forbidden_recognizes_rate_limits_from_messages_or_headers() {
        for body in [
            r#"{"message":"API rate limit exceeded for this installation"}"#,
            r#"{"message":"You have exceeded a secondary rate limit."}"#,
            r#"{"message":"You have triggered an Abuse Detection mechanism."}"#,
        ] {
            let err = forbidden_snapshot_error("X-RateLimit-Remaining: 42\r\n", body).await;
            assert!(
                matches!(err, GitHubTimelineClientError::RateLimited(_)),
                "{body}"
            );
        }

        for headers in ["X-RateLimit-Remaining: 0\r\n", "Retry-After: 60\r\n"] {
            let err = forbidden_snapshot_error(headers, "{}").await;
            assert!(
                matches!(err, GitHubTimelineClientError::RateLimited(_)),
                "{headers}"
            );
        }
    }

    #[tokio::test]
    async fn forbidden_preserves_auth_for_malformed_nested_or_unrelated_messages() {
        for body in [
            r#"{"message":"API rate limit exceeded""#,
            r#"{"message":"Forbidden","error":{"message":"secondary rate limit"}}"#,
            r#"{"message":"API rate limit information is unavailable"}"#,
            r#"{"message":"Resource not accessible by integration"}"#,
        ] {
            let err = forbidden_snapshot_error("X-RateLimit-Remaining: 42\r\n", body).await;
            assert!(matches!(err, GitHubTimelineClientError::Auth(_)), "{body}");
        }
    }

    #[tokio::test]
    async fn github_app_evicts_cached_token_on_401_and_retries_once() {
        let tmp = tempfile::tempdir().unwrap();
        let key_path = tmp.path().join("test-timeline-app.pem");
        let keygen = std::process::Command::new("openssl")
            .args(["genrsa", "-out", &key_path.display().to_string(), "2048"])
            .output()
            .expect("openssl genrsa should run");
        assert!(keygen.status.success(), "openssl genrsa failed");

        let mint_calls = Arc::new(AtomicUsize::new(0));
        let issue45_v1_calls = Arc::new(AtomicUsize::new(0));
        let issue46_calls = Arc::new(AtomicUsize::new(0));

        let mint_calls_srv = Arc::clone(&mint_calls);
        let issue45_v1_srv = Arc::clone(&issue45_v1_calls);
        let issue46_srv = Arc::clone(&issue46_calls);

        let base_url = spawn_mock_server(move |req| {
            let first_line = req.lines().next().unwrap_or("");

            if first_line.starts_with("GET /repos/octo/demo/installation ") {
                let body = r#"{"id":777,"permissions":{"metadata":"read","issues":"read","pull_requests":"read","contents":"read"}}"#;
                return format!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
            }

            if first_line.starts_with("POST /app/installations/777/access_tokens ") {
                let n = mint_calls_srv.fetch_add(1, Ordering::SeqCst) + 1;
                let expires_at = (Utc::now() + Duration::hours(1)).to_rfc3339();
                let body = format!(
                    r#"{{"token":"ghs_timeline_token_v{n}","expires_at":"{expires_at}","permissions":{{"metadata":"read","issues":"read","pull_requests":"read","contents":"read"}}}}"#
                );
                return format!(
                    "HTTP/1.1 201 Created\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
            }

            if first_line.starts_with("GET /repos/octo/demo/issues/45 ") {
                if req.contains("authorization: Bearer ghs_timeline_token_v1") {
                    let prev = issue45_v1_srv.fetch_add(1, Ordering::SeqCst);
                    if prev >= 1 {
                        let body = r#"{"message":"Bad credentials"}"#;
                        return format!(
                            "HTTP/1.1 401 Unauthorized\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                            body.len()
                        );
                    }
                }
                let body = r#"{
                    "number": 45,
                    "state": "open",
                    "state_reason": null,
                    "labels": [],
                    "created_at": "2026-12-11T10:00:00Z",
                    "closed_at": null,
                    "updated_at": "2026-12-11T10:05:00Z"
                }"#;
                return format!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
            }

            if first_line.starts_with("GET /repos/octo/demo/issues/46 ") {
                issue46_srv.fetch_add(1, Ordering::SeqCst);
                let body = r#"{"message":"Bad credentials"}"#;
                return format!(
                    "HTTP/1.1 401 Unauthorized\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
            }

            "HTTP/1.1 404 Not Found\r\nConnection: close\r\nContent-Length: 0\r\n\r\n".to_string()
        })
        .await;

        let client =
            HttpGitHubTimelineClient::from_read_only_app("12345", &key_path, SecretRedactor::new())
                .unwrap()
                .with_api_base_url(base_url);

        // First call mints v1 and caches it.
        let first = client
            .fetch_issue_snapshot("octo/demo", 45, None)
            .await
            .unwrap();
        assert!(matches!(first, ConditionalResponse::Modified { .. }));
        assert_eq!(mint_calls.load(Ordering::SeqCst), 1);

        // Second call uses cached v1 -> server returns 401 -> client evicts v1, mints v2, and retries once.
        let second = client
            .fetch_issue_snapshot("octo/demo", 45, None)
            .await
            .unwrap();
        assert!(matches!(second, ConditionalResponse::Modified { .. }));
        assert_eq!(mint_calls.load(Ordering::SeqCst), 2);

        // Persistent 401 retries only once (minting v3) and then returns Auth error.
        let persistent_401 = client.fetch_issue_snapshot("octo/demo", 46, None).await;
        assert!(matches!(
            persistent_401,
            Err(GitHubTimelineClientError::Auth(_))
        ));
        assert_eq!(issue46_calls.load(Ordering::SeqCst), 2);
        assert_eq!(mint_calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn static_read_only_token_does_not_retry_on_401() {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_srv = Arc::clone(&calls);

        let base_url = spawn_mock_server(move |_req| {
            calls_srv.fetch_add(1, Ordering::SeqCst);
            let body = r#"{"message":"Bad credentials"}"#;
            format!(
                "HTTP/1.1 401 Unauthorized\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
        })
        .await;

        let client = HttpGitHubTimelineClient::from_read_only_token(
            SecretString::new("github_pat_readonly_static_401"),
            SecretRedactor::new(),
        )
        .unwrap()
        .with_api_base_url(base_url);

        let err = client.fetch_issue_snapshot("octo/demo", 99, None).await;
        assert!(matches!(err, Err(GitHubTimelineClientError::Auth(_))));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn synthetic_cross_reference_identity_survives_linkage_changes() {
        let observe =
            |number, body: &str, closing_issues, id: Option<u64>, node_id: Option<&str>| {
                let raw = serde_json::from_value(serde_json::json!({
                    "event":"cross-referenced", "created_at":"2026-12-11T10:00:00Z",
                    "actor":{"login":"author"}, "id":id, "node_id":node_id,
                    "source":{"issue":{"number":number,"body":body,"pull_request":{},
                        "repository":{"full_name":"octo/demo"}}}
                }))
                .unwrap();
                normalize_timeline_event(
                    "octo/demo",
                    GitHubTimelineTarget::Issue(45),
                    raw,
                    Some(&TimelinePrProvenance {
                        closing_issues,
                        trace: None,
                        missing_trace: false,
                    }),
                    None,
                    &TrustedActorPolicy::default(),
                )
                .unwrap()
                .0
            };
        let fallback = observe(71, "Closes #45", None, None, None);
        let rejected = observe(71, "Closes #45", Some(vec![]), None, None);
        let incidental = observe(72, "Related", None, None, None);
        let linked = observe(72, "Related", Some(vec![45]), None, None);
        assert_eq!(fallback.pr_number, Some(71));
        assert_eq!(rejected.pr_number, None);
        assert_eq!(incidental.pr_number, None);
        assert_eq!(linked.pr_number, Some(72));
        assert_eq!(fallback.github_event_id, rejected.github_event_id);
        assert_eq!(incidental.github_event_id, linked.github_event_id);
        assert_ne!(fallback.github_event_id, linked.github_event_id);
        assert_eq!(
            observe(71, "", None, Some(7), Some("node")).github_event_id,
            "7"
        );
        assert_eq!(
            observe(71, "", None, None, Some("node")).github_event_id,
            "node"
        );
    }

    #[test]
    fn normalize_timeline_event_only_links_authoritative_same_repo_prs() {
        let occurred_at = DateTime::parse_from_rfc3339("2026-12-11T10:30:00Z")
            .unwrap()
            .with_timezone(&Utc);

        let make_raw = |event: &str,
                        pr_num: u64,
                        body: Option<&str>,
                        source_repo: Option<&str>,
                        is_pr: bool| ApiTimelineEvent {
            id: Some(1),
            node_id: None,
            event: Some(event.to_string()),
            actor: Some(ApiActor {
                login: "agent-a[bot]".to_string(),
            }),
            user: None,
            state: None,
            label: None,
            commit_id: None,
            state_reason: None,
            created_at: Some(occurred_at),
            submitted_at: None,
            committer: None,
            source: Some(ApiTimelineSource {
                issue: Some(ApiTimelineSourceIssue {
                    number: pr_num,
                    body: body.map(ToOwned::to_owned),
                    pull_request: is_pr
                        .then(|| serde_json::json!({"url": "https://api.github.com"})),
                    repository: source_repo.map(|r| ApiTimelineSourceRepo {
                        full_name: Some(r.to_string()),
                    }),
                }),
            }),
        };

        let empty_policy = TrustedActorPolicy::default();

        for (number, repo) in [(45, Some("octo/demo")), (77, None)] {
            let (event, _) = normalize_timeline_event(
                "octo/demo",
                GitHubTimelineTarget::Issue(45),
                make_raw("connected", number, None, repo, true),
                None,
                None,
                &empty_policy,
            )
            .unwrap();
            assert_eq!(event.pr_number, None);
        }

        // Native `connected` event links the PR even without a body.
        let (connected, _) = normalize_timeline_event(
            "octo/demo",
            GitHubTimelineTarget::Issue(45),
            make_raw("connected", 77, None, Some("octo/demo"), true),
            None,
            None,
            &empty_policy,
        )
        .unwrap();
        assert_eq!(connected.event_type, "connected");
        assert_eq!(connected.pr_number, Some(77));

        // `cross-referenced` with verified closing keyword promotes to `connected` with `pr_number`.
        let (verified_xref, _) = normalize_timeline_event(
            "octo/demo",
            GitHubTimelineTarget::Issue(45),
            make_raw(
                "cross-referenced",
                78,
                Some("Summary\n\nFixes: octo/demo#45"),
                Some("octo/demo"),
                true,
            ),
            None,
            None,
            &empty_policy,
        )
        .unwrap();
        assert_eq!(verified_xref.event_type, "connected");
        assert_eq!(verified_xref.pr_number, Some(78));

        // Incidental `cross-referenced` mention does not link `pr_number`.
        let (incidental_xref, _) = normalize_timeline_event(
            "octo/demo",
            GitHubTimelineTarget::Issue(157),
            make_raw(
                "cross-referenced",
                223,
                Some("Mentions #157 and #158.\n\nCloses #21"),
                Some("octo/demo"),
                true,
            ),
            None,
            None,
            &empty_policy,
        )
        .unwrap();
        assert_eq!(incidental_xref.event_type, "cross-referenced");
        assert_eq!(incidental_xref.pr_number, None);

        // Cross-repo PR `cross-referenced` does not link a foreign PR number into `octo/demo`.
        let (cross_repo_xref, _) = normalize_timeline_event(
            "octo/demo",
            GitHubTimelineTarget::Issue(45),
            make_raw(
                "cross-referenced",
                99,
                Some("Closes octo/demo#45"),
                Some("other/repo"),
                true,
            ),
            None,
            None,
            &empty_policy,
        )
        .unwrap();
        assert_eq!(cross_repo_xref.event_type, "cross-referenced");
        assert_eq!(cross_repo_xref.pr_number, None);

        // Issue-to-issue `cross-referenced` (not a PR) does not link `pr_number`.
        let (issue_xref, _) = normalize_timeline_event(
            "octo/demo",
            GitHubTimelineTarget::Issue(45),
            make_raw(
                "cross-referenced",
                50,
                Some("Closes #45"),
                Some("octo/demo"),
                false,
            ),
            None,
            None,
            &empty_policy,
        )
        .unwrap();
        assert_eq!(issue_xref.event_type, "cross-referenced");
        assert_eq!(issue_xref.pr_number, None);
    }

    #[tokio::test]
    async fn request_timeout_returns_request_error() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let _stalled_server = tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = vec![0u8; 4096];
                let _ = socket.read(&mut buf).await;
                // Hold the socket open without responding so the client's request timeout fires.
                tokio::time::sleep(StdDuration::from_secs(30)).await;
            }
        });

        let client = HttpGitHubTimelineClient::from_read_only_token(
            SecretString::new("github_pat_readonly_timeout_test"),
            SecretRedactor::new(),
        )
        .unwrap()
        .with_api_base_url(format!("http://{addr}"))
        .with_timeouts(StdDuration::from_secs(1), StdDuration::from_millis(100))
        .unwrap();

        let result = tokio::time::timeout(
            StdDuration::from_secs(2),
            client.fetch_issue_snapshot("octo/demo", 1, None),
        )
        .await
        .expect("client request timeout should fire well before outer timeout");

        assert!(matches!(result, Err(GitHubTimelineClientError::Request(_))));
    }

    fn make_timeline_events_json(start_id: u64, count: usize) -> String {
        let events: Vec<serde_json::Value> = (0..count)
            .map(|offset| {
                let id = start_id + offset as u64;
                serde_json::json!({
                    "id": id,
                    "event": "labeled",
                    "actor": { "login": "octocat" },
                    "label": { "name": format!("tag-{id}") },
                    "created_at": "2026-12-13T10:00:00Z"
                })
            })
            .collect();
        serde_json::to_string(&events).unwrap()
    }

    fn extract_host(req: &str) -> &str {
        req.lines()
            .find_map(|l| {
                l.strip_prefix("host: ")
                    .or_else(|| l.strip_prefix("Host: "))
            })
            .expect("HTTP Host header present")
            .trim()
    }

    #[tokio::test]
    async fn full_100_item_timeline_suppresses_etag_and_discovers_event_101_on_next_poll() {
        let phase = Arc::new(AtomicUsize::new(0));
        let phase_srv = Arc::clone(&phase);

        let base_url = spawn_mock_server(move |req| {
            let host = extract_host(&req);
            if req.contains("/issues?") {
                // 50 issues + 50 PRs = 100 raw items on page 1 -> full page must suppress ETag
                // even though PRs are filtered out afterwards.
                let items: Vec<serde_json::Value> = (1..=100)
                    .map(|num| {
                        let mut obj = serde_json::json!({
                            "number": num,
                            "state": "open",
                            "state_reason": null,
                            "labels": [],
                            "created_at": "2026-12-13T10:00:00Z",
                            "closed_at": null,
                            "updated_at": "2026-12-13T10:05:00Z"
                        });
                        if num > 50 {
                            obj["pull_request"] = serde_json::json!({
                                "url": format!("https://api.github.com/repos/octo/demo/pulls/{num}")
                            });
                        }
                        obj
                    })
                    .collect();
                let body = serde_json::to_string(&items).unwrap();
                return format!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nETag: W/\"issues-100\"\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
            }

            if req.contains("page=2") {
                let body = make_timeline_events_json(101, 1);
                return format!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
            }

            match phase_srv.load(Ordering::SeqCst) {
                0 => {
                    // Poll 1: 99 events (partial page -> ETag retained).
                    let body = make_timeline_events_json(1, 99);
                    format!(
                        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nETag: W/\"tl-99\"\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    )
                }
                1 => {
                    // Poll 2: still 99 events -> 304 Not Modified.
                    assert!(req.contains("if-none-match: W/\"tl-99\""));
                    "HTTP/1.1 304 Not Modified\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
                        .to_string()
                }
                2 => {
                    // Poll 3: grows to exactly 100 events with no Link header.
                    assert!(req.contains("if-none-match: W/\"tl-99\""));
                    let body = make_timeline_events_json(1, 100);
                    format!(
                        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nETag: W/\"tl-100\"\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    )
                }
                _ => {
                    // Poll 4: event 101 arrives on page 2. Client must NOT send If-None-Match
                    // because the 100-item response suppressed the ETag.
                    assert!(!req.to_ascii_lowercase().contains("if-none-match:"));
                    let body = make_timeline_events_json(1, 100);
                    format!(
                        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nETag: W/\"tl-100\"\r\nLink: <http://{host}/repos/octo/demo/issues/262/timeline?per_page=100&page=2>; rel=\"next\"\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    )
                }
            }
        })
        .await;

        let client = HttpGitHubTimelineClient::from_read_only_token(
            SecretString::new("github_pat_readonly_100_boundary"),
            SecretRedactor::new(),
        )
        .unwrap()
        .with_api_base_url(base_url);

        // Poll 1: 99 events -> returns ETag.
        let ConditionalResponse::Modified {
            value: evs_99,
            etag: etag_99,
        } = client
            .fetch_issue_timeline("octo/demo", 262, None)
            .await
            .unwrap()
        else {
            panic!("expected Modified for 99-item timeline");
        };
        assert_eq!(evs_99.events.len(), 99);
        assert_eq!(etag_99.as_deref(), Some("W/\"tl-99\""));

        // Poll 2: 99 events unchanged -> 304 Not Modified.
        phase.store(1, Ordering::SeqCst);
        let not_mod = client
            .fetch_issue_timeline("octo/demo", 262, etag_99.as_deref())
            .await
            .unwrap();
        assert_eq!(not_mod, ConditionalResponse::NotModified);

        // Poll 3: 100 events (exact page boundary) -> ETag must be suppressed (`None`).
        phase.store(2, Ordering::SeqCst);
        let ConditionalResponse::Modified {
            value: evs_100,
            etag: etag_100,
        } = client
            .fetch_issue_timeline("octo/demo", 262, etag_99.as_deref())
            .await
            .unwrap()
        else {
            panic!("expected Modified for 100-item timeline");
        };
        assert_eq!(evs_100.events.len(), 100);
        assert_eq!(etag_100, None);

        // Poll 4: event 101 arrives on page 2 -> reconciler polls with `etag_100` (`None`) and sees it.
        phase.store(3, Ordering::SeqCst);
        let ConditionalResponse::Modified {
            value: evs_101,
            etag: etag_101,
        } = client
            .fetch_issue_timeline("octo/demo", 262, etag_100.as_deref())
            .await
            .unwrap()
        else {
            panic!("expected Modified for 101-item timeline");
        };
        assert_eq!(evs_101.events.len(), 101);
        assert_eq!(evs_101.events[100].github_event_id, "101");
        assert_eq!(etag_101, None);

        // Full 100-item raw `/issues` page (50 issues + 50 filtered PRs) also suppresses ETag.
        let since = DateTime::parse_from_rfc3339("2026-12-13T09:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let ConditionalResponse::Modified {
            value: issues,
            etag: issues_etag,
        } = client
            .list_recently_updated_issues("octo/demo", since, None)
            .await
            .unwrap()
        else {
            panic!("expected Modified for full /issues page");
        };
        assert_eq!(issues.len(), 50);
        assert_eq!(issues_etag, None);
    }

    #[tokio::test]
    async fn not_modified_304_with_next_link_refetches_uncached_and_evicts_etag() {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_srv = Arc::clone(&calls);

        let base_url = spawn_mock_server(move |req| {
            let n = calls_srv.fetch_add(1, Ordering::SeqCst);
            let host = extract_host(&req);

            if n == 0 {
                assert!(req.contains("if-none-match: W/\"stale-100\""));
                return format!(
                    "HTTP/1.1 304 Not Modified\r\nConnection: close\r\nETag: W/\"stale-100\"\r\nLink: <http://{host}/repos/octo/demo/issues/262/timeline?per_page=100&page=2>; rel=\"next\"\r\nContent-Length: 0\r\n\r\n"
                );
            }

            if req.contains("page=2") {
                let body = make_timeline_events_json(101, 1);
                return format!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
            }

            // Uncached page 1 re-fetch triggered by 304 + rel="next".
            assert!(!req.to_ascii_lowercase().contains("if-none-match:"));
            let body = make_timeline_events_json(1, 100);
            format!(
                "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nETag: W/\"stale-100\"\r\nLink: <http://{host}/repos/octo/demo/issues/262/timeline?per_page=100&page=2>; rel=\"next\"\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
        })
        .await;

        let client = HttpGitHubTimelineClient::from_read_only_token(
            SecretString::new("github_pat_readonly_304_link"),
            SecretRedactor::new(),
        )
        .unwrap()
        .with_api_base_url(base_url);

        let ConditionalResponse::Modified { value, etag } = client
            .fetch_issue_timeline("octo/demo", 262, Some("W/\"stale-100\""))
            .await
            .unwrap()
        else {
            panic!("expected Modified after 304 carrying rel=next");
        };
        let value = value.events;
        assert_eq!(value.len(), 101);
        assert_eq!(value[100].github_event_id, "101");
        assert_eq!(etag, None);
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn combines_multiple_link_headers_comma_query_params_and_rfc8288_rels() {
        let base_url = spawn_mock_server(|req| {
            let host = extract_host(&req);
            if req.contains("page=3") {
                assert!(req.contains("labels=a,b"));
                let body = make_timeline_events_json(3, 1);
                return format!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
            }
            if req.contains("page=2") {
                assert!(req.contains("labels=a,b"));
                let body = make_timeline_events_json(2, 1);
                return format!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nLink: <http://{host}/api/v3/repos/octo/demo/issues/45/timeline?labels=a,b&per_page=100&page=3>; rel=\"collection next\"\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
            }
            // Page 1 returns two separate Link headers, with rel=next unquoted in the second
            // header and a comma inside the query string.
            let body = make_timeline_events_json(1, 1);
            format!(
                "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nLink: <http://{host}/api/v3/repos/octo/demo/issues/45/timeline?page=1>; rel=\"first\"\r\nLink: <http://{host}/api/v3/repos/octo/demo/issues/45/timeline?labels=a,b&per_page=100&page=2>; rel=next\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
        })
        .await;

        let client = HttpGitHubTimelineClient::from_read_only_token(
            SecretString::new("github_pat_readonly_multi_link"),
            SecretRedactor::new(),
        )
        .unwrap()
        .with_api_base_url(format!("{base_url}/api/v3"));

        let ConditionalResponse::Modified { value, etag } = client
            .fetch_issue_timeline("octo/demo", 45, None)
            .await
            .unwrap()
        else {
            panic!("expected Modified response across 3 pages");
        };
        assert_eq!(etag, None);
        let ids: Vec<&str> = value
            .events
            .iter()
            .map(|e| e.github_event_id.as_str())
            .collect();
        assert_eq!(ids, vec!["1", "2", "3"]);
    }

    #[tokio::test]
    async fn rejects_cross_host_userinfo_and_outside_base_path_links() {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_srv = Arc::clone(&calls);

        let base_url = spawn_mock_server(move |req| {
            calls_srv.fetch_add(1, Ordering::SeqCst);
            let host = extract_host(&req);

            if req.contains("/issues/1/timeline") {
                return "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nLink: <https://evil.example.com/repos/octo/demo/issues/1/timeline?page=2>; rel=\"next\"\r\nContent-Length: 2\r\n\r\n[]"
                    .to_string();
            }
            if req.contains("/issues/2/timeline") {
                return format!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nLink: <http://attacker@{host}/api/v3/repos/octo/demo/issues/2/timeline?page=2>; rel=\"next\"\r\nContent-Length: 2\r\n\r\n[]"
                );
            }
            if req.contains("/issues/3/timeline") {
                return format!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nLink: <http://{host}/repos/octo/demo/issues/3/timeline?page=2>; rel=\"next\"\r\nContent-Length: 2\r\n\r\n[]"
                );
            }
            // Issue 4: cross-host Link on 304 Not Modified must also fail closed without re-fetching.
            "HTTP/1.1 304 Not Modified\r\nConnection: close\r\nLink: <https://evil.example.com/api/v3/repos/octo/demo/issues/4/timeline?page=2>; rel=\"next\"\r\nContent-Length: 0\r\n\r\n"
                .to_string()
        })
        .await;

        let client = HttpGitHubTimelineClient::from_read_only_token(
            SecretString::new("github_pat_readonly_link_security"),
            SecretRedactor::new(),
        )
        .unwrap()
        .with_api_base_url(format!("{base_url}/api/v3"));

        for (issue, etag) in [(1, None), (2, None), (3, None), (4, Some("W/\"e4\""))] {
            let err = client
                .fetch_issue_timeline("octo/demo", issue, etag)
                .await
                .unwrap_err();
            assert!(
                matches!(err, GitHubTimelineClientError::Request(_)),
                "issue {issue} should reject unsafe Link with Request error, got {err:?}"
            );
        }
        // Exactly one request per rejected case — no second request ever issued.
        assert_eq!(calls.load(Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn detects_pagination_loops_and_enforces_page_cap() {
        // 1. Self-looping next link fails on page 1 without issuing a second request.
        let self_loop_calls = Arc::new(AtomicUsize::new(0));
        let self_loop_srv = Arc::clone(&self_loop_calls);
        let self_loop_base = spawn_mock_server(move |req| {
            self_loop_srv.fetch_add(1, Ordering::SeqCst);
            let host = extract_host(&req);
            format!(
                "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nLink: <http://{host}/repos/octo/demo/issues/10/timeline?per_page=100>; rel=\"next\"\r\nContent-Length: 2\r\n\r\n[]"
            )
        })
        .await;
        let client_self = HttpGitHubTimelineClient::from_read_only_token(
            SecretString::new("github_pat_readonly_loop_1"),
            SecretRedactor::new(),
        )
        .unwrap()
        .with_api_base_url(self_loop_base);
        let err = client_self
            .fetch_issue_timeline("octo/demo", 10, None)
            .await
            .unwrap_err();
        assert!(matches!(err, GitHubTimelineClientError::Request(msg) if msg.contains("loop")));
        assert_eq!(self_loop_calls.load(Ordering::SeqCst), 1);

        // 2. Two-page cycle (page 1 -> page 2 -> page 1) fails without re-fetching page 1.
        let cycle_calls = Arc::new(AtomicUsize::new(0));
        let cycle_srv = Arc::clone(&cycle_calls);
        let cycle_base = spawn_mock_server(move |req| {
            cycle_srv.fetch_add(1, Ordering::SeqCst);
            let host = extract_host(&req);
            let next = if req.contains("page=2") {
                format!("http://{host}/repos/octo/demo/issues/11/timeline?per_page=100")
            } else {
                format!("http://{host}/repos/octo/demo/issues/11/timeline?per_page=100&page=2")
            };
            format!(
                "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nLink: <{next}>; rel=\"next\"\r\nContent-Length: 2\r\n\r\n[]"
            )
        })
        .await;
        let client_cycle = HttpGitHubTimelineClient::from_read_only_token(
            SecretString::new("github_pat_readonly_loop_2"),
            SecretRedactor::new(),
        )
        .unwrap()
        .with_api_base_url(cycle_base);
        let err = client_cycle
            .fetch_issue_timeline("octo/demo", 11, None)
            .await
            .unwrap_err();
        assert!(matches!(err, GitHubTimelineClientError::Request(msg) if msg.contains("loop")));
        assert_eq!(cycle_calls.load(Ordering::SeqCst), 2);

        // 3. Deterministic page cap errors explicitly instead of silently truncating.
        let cap_calls = Arc::new(AtomicUsize::new(0));
        let cap_srv = Arc::clone(&cap_calls);
        let cap_base = spawn_mock_server(move |req| {
            let n = cap_srv.fetch_add(1, Ordering::SeqCst) + 1;
            let host = extract_host(&req);
            let next_page = n + 1;
            format!(
                "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nLink: <http://{host}/repos/octo/demo/issues/12/timeline?per_page=100&page={next_page}>; rel=\"next\"\r\nContent-Length: 2\r\n\r\n[]"
            )
        })
        .await;
        let client_cap = HttpGitHubTimelineClient::from_read_only_token(
            SecretString::new("github_pat_readonly_cap"),
            SecretRedactor::new(),
        )
        .unwrap()
        .with_api_base_url(cap_base)
        .with_max_pagination_pages(2);
        let err = client_cap
            .fetch_issue_timeline("octo/demo", 12, None)
            .await
            .unwrap_err();
        assert!(
            matches!(err, GitHubTimelineClientError::Request(msg) if msg.contains("safety limit"))
        );
        assert_eq!(cap_calls.load(Ordering::SeqCst), 2);
    }

    fn xref(number: u64, body: Option<&str>) -> serde_json::Value {
        serde_json::json!({
            "event": "cross-referenced", "created_at": "2026-12-11T10:00:00Z",
            "source": {"issue": {
                "number": number, "body": body, "pull_request": {},
                "repository": {"full_name": "octo/demo"}
            }}
        })
    }

    async fn timeline_with_first_batch_response(
        status: &'static str,
        body: &'static str,
    ) -> (HttpGitHubTimelineClient, Arc<AtomicUsize>) {
        let timeline: Vec<_> = (1..=21).map(|n| xref(n, Some("Closes #45"))).collect();
        let timeline = serde_json::to_string(&timeline).unwrap();
        let queries = Arc::new(AtomicUsize::new(0));
        let calls = Arc::clone(&queries);
        let base_url = spawn_mock_server(move |req| {
            if req.starts_with("GET /repos/octo/demo/issues/45/timeline") {
                return format!(
                    "HTTP/1.1 200 OK\r\nDate: Fri, 11 Dec 2026 11:00:00 GMT\r\nConnection: close\r\nETag: \"new\"\r\nContent-Length: {}\r\n\r\n{timeline}",
                    timeline.len()
                );
            }
            assert!(req.starts_with("POST /graphql "));
            let (status, body) = if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                (status, body)
            } else {
                (
                    "200 OK",
                    r#"{"data":{"repository":{"pr21":{"closingIssuesReferences":{"totalCount":0,"pageInfo":{"hasNextPage":false},"nodes":[]}}}}}"#,
                )
            };
            format!(
                "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
        })
        .await;
        let client = HttpGitHubTimelineClient::from_read_only_token(
            SecretString::new("github_pat_readonly_linkage"),
            SecretRedactor::new(),
        )
        .unwrap()
        .with_api_base_url(base_url);
        (client, queries)
    }

    #[tokio::test]
    async fn timeline_hydration_stops_at_first_rate_limited_batch() {
        for (status, body) in [
            ("429 Too Many Requests", "{}"),
            ("403 Forbidden", r#"{"message":"secondary rate limit"}"#),
            ("200 OK", r#"{"errors":[{"type":"RATE_LIMITED"}]}"#),
            (
                "200 OK",
                r#"{"data":{"repository":{"pr2":null}},"errors":[{"type":"NOT_FOUND","path":["repository","pr1"]},{"type":"RATE_LIMITED","path":["repository","pr2"]}]}"#,
            ),
        ] {
            let (client, queries) = timeline_with_first_batch_response(status, body).await;
            let result = client
                .fetch_issue_timeline("octo/demo", 45, Some("\"old\""))
                .await;
            assert_eq!(queries.load(Ordering::SeqCst), 1, "{status}: {body}");
            assert!(matches!(
                result,
                Err(GitHubTimelineClientError::RateLimited(_))
            ));
        }
    }

    #[tokio::test]
    async fn timeline_hydration_retries_unavailable_references_without_skipping_later_batches() {
        for (status, body) in [
            ("503 Service Unavailable", ""),
            ("403 Forbidden", r#"{"message":"Resource not accessible"}"#),
        ] {
            let (client, queries) = timeline_with_first_batch_response(status, body).await;
            let ConditionalResponse::Modified { value, etag } = client
                .fetch_issue_timeline("octo/demo", 45, None)
                .await
                .unwrap()
            else {
                panic!("expected modified timeline");
            };
            assert_eq!(queries.load(Ordering::SeqCst), 2);
            assert!(value.coverage.is_none());
            assert_eq!(etag, None, "retry unavailable references on the next poll");
            assert_eq!(value.events[0].pr_number, Some(1), "Markdown fallback");
            assert_eq!(
                value.events[20].pr_number, None,
                "complete empty connection"
            );
        }
    }

    #[tokio::test]
    async fn synthetic_cross_reference_repair_excludes_duplicates_and_native_keys() {
        use serde_json::json;

        let reference = |event: &str, actor: &str| {
            json!({
                "event":event,"actor":{"login":actor},"created_at":"2026-12-11T10:00:00Z",
                "source":{"issue":{"number":71,"pull_request":{},"repository":{"full_name":"octo/demo"}}}
            })
        };
        let timeline = json!([
            reference("cross-referenced", "duplicate"),
            reference("cross-referenced", "duplicate"),
            reference("cross-referenced", "native"),
            reference("connected", "native"),
            reference("cross-referenced", "unique"),
        ]);
        let base_url = spawn_mock_server(move |req| {
            let body = if req.starts_with("POST /graphql ") {
                json!({"data":{"repository":{"pr71":{"closingIssuesReferences":{
                    "totalCount":0,"pageInfo":{"hasNextPage":false},"nodes":[]
                }}}}})
                .to_string()
            } else {
                timeline.to_string()
            };
            format!(
                "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
        })
        .await;
        let client = HttpGitHubTimelineClient::from_read_only_token(
            SecretString::new("github_pat_readonly_linkage"),
            SecretRedactor::new(),
        )
        .unwrap()
        .with_api_base_url(base_url);
        let ConditionalResponse::Modified { value, .. } = client
            .fetch_issue_timeline("octo/demo", 45, None)
            .await
            .unwrap()
        else {
            panic!("expected modified timeline");
        };
        assert!(!value.incomplete_linkage);
        assert_eq!(value.legacy_links.len(), 1);
        assert!(
            value
                .legacy_links
                .contains_key(&value.events[4].github_event_id)
        );
    }

    #[tokio::test]
    async fn timeline_batches_distinct_local_prs_and_prefers_complete_closing_references() {
        use serde_json::json;

        let mut foreign = xref(80, Some("Closes #45"));
        foreign["source"]["issue"]["repository"]["full_name"] = json!("other/demo");
        let trace_id = fabrica_core::telemetry::compute_issue_trace_id("octo/demo", 45);
        let trace = format!(
            "<!-- fabrica:trace v=1 issue=45 trace_id={trace_id} claimed_at=2026-12-11T09:50:00Z -->"
        );
        let timeline = json!([
            xref(71, None),
            {"event":"labeled", "label":{"name":"triaged"}, "created_at":"2026-12-11T10:01:00Z"},
            xref(72, Some("Closes #45")),
            xref(73, Some("Fixes OCTO/demo#45")),
            xref(74, Some("Fixes other/demo#45")),
            xref(75, Some("Fixes octo/demo#45")),
            xref(76, Some(&trace)),
            xref(71, Some("Related work")),
            foreign,
            xref(76, Some(&trace)),
            xref(77, Some(&trace)),
        ]);
        let local = |number| json!({"number":number, "repository":{"nameWithOwner":"OCTO/Demo"}});
        let connection = |nodes: Vec<serde_json::Value>| {
            json!({"closingIssuesReferences": {
                "totalCount": nodes.len(), "pageInfo": {"hasNextPage": false}, "nodes": nodes
            }})
        };
        let graphql = json!({
            "data":{"repository":{
                "pr71": connection(vec![local(45)]),
                "pr72": connection(vec![]),
                "pr73": connection(vec![]),
                "pr74": null,
                "pr75": connection(vec![json!({"number":45,"repository":{"nameWithOwner":"other/demo"}})]),
                "pr76": connection(vec![local(99), local(99)]),
                "pr77": connection(vec![local(98), local(99)])
            }},
            "errors":[{"path":["repository","pr73","closingIssuesReferences"]}]
        });
        let queries = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = Arc::clone(&queries);
        let pr_calls = Arc::new(AtomicUsize::new(0));
        let calls = Arc::clone(&pr_calls);
        let base_url = spawn_mock_server(move |req| {
            let body = if req.starts_with("GET /repos/octo/demo/issues/45/timeline") {
                timeline.to_string()
            } else if req.starts_with("POST /graphql ") {
                let payload: serde_json::Value =
                    serde_json::from_str(req.split_once("\r\n\r\n").unwrap().1).unwrap();
                recorded.lock().unwrap().push(payload);
                graphql.to_string()
            } else {
                calls.fetch_add(1, Ordering::SeqCst);
                let branch = json!({"repo":{"full_name":"octo/demo"}});
                json!({"head":branch,"base":branch,"user":{"login":"author"}}).to_string()
            };
            format!(
                "HTTP/1.1 200 OK\r\nConnection: close\r\nETag: \"timeline\"\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
        })
        .await;
        let client = HttpGitHubTimelineClient::from_read_only_token(
            SecretString::new("github_pat_readonly_linkage"),
            SecretRedactor::new(),
        )
        .unwrap()
        .with_api_base_url(base_url);
        let ConditionalResponse::Modified { value, etag } = client
            .fetch_issue_timeline("octo/demo", 45, None)
            .await
            .unwrap()
        else {
            panic!("expected modified timeline");
        };
        assert_eq!(etag, None, "retry unavailable references on the next poll");
        assert!(value.incomplete_linkage);
        assert!(value.legacy_links.is_empty());
        let value = value.events;
        assert_eq!(
            value
                .iter()
                .map(|e| (e.event_type.as_str(), e.pr_number))
                .collect::<Vec<_>>(),
            [
                ("connected", Some(71)),
                ("labeled", None),
                ("cross-referenced", None),
                ("connected", Some(73)),
                ("cross-referenced", None),
                ("cross-referenced", None),
                ("cross-referenced", None),
                ("connected", Some(71)),
                ("cross-referenced", None),
                ("cross-referenced", None),
                ("connected", Some(77)),
            ]
        );
        assert_eq!(value[1].label_name.as_deref(), Some("triaged"));
        assert_eq!(pr_calls.load(Ordering::SeqCst), 2);
        let queries = queries.lock().unwrap();
        assert_eq!(queries.len(), 1);
        assert_eq!(
            queries[0]["variables"],
            json!({"owner":"octo","name":"demo"})
        );
        let query = queries[0]["query"].as_str().unwrap();
        assert_eq!(query.matches("pullRequest(number:").count(), 7);
        for number in 71..=77 {
            assert_eq!(query.matches(&format!("pr{number}:")).count(), 1);
        }
    }

    #[tokio::test]
    async fn fetch_issue_timeline_verifies_pr_trace_fork_provenance_backlog_exclusion_and_fallback()
    {
        let trace_45 = fabrica_core::telemetry::compute_issue_trace_id("octo/demo", 45);
        let trace_1 = fabrica_core::telemetry::compute_issue_trace_id("octo/demo", 1);

        let timeline_45 = serde_json::json!([
            {
                "node_id": "CE_non_fork_trace",
                "event": "cross-referenced",
                "actor": { "login": "octo-agent-carlos[bot]" },
                "created_at": "2026-12-11T10:00:00Z",
                "source": {
                    "issue": {
                        "number": 71,
                        "body": format!("<!-- fabrica:trace v=1 issue=45 trace_id={trace_45} claimed_at=2026-12-11T09:50:00Z -->"),
                        "repository": { "full_name": "octo/demo" },
                        "pull_request": { "url": "https://api.github.com/repos/octo/demo/pulls/71" }
                    }
                }
            },
            {
                "node_id": "CE_untrusted_fork_trace",
                "event": "cross-referenced",
                "actor": { "login": "external-forker" },
                "created_at": "2026-12-11T10:05:00Z",
                "source": {
                    "issue": {
                        "number": 72,
                        "body": format!("<!-- fabrica:trace v=1 issue=45 trace_id={trace_45} claimed_at=2026-12-11T09:51:00Z -->"),
                        "repository": { "full_name": "octo/demo" },
                        "pull_request": { "url": "https://api.github.com/repos/octo/demo/pulls/72" }
                    }
                }
            },
            {
                "node_id": "CE_trusted_fork_trace",
                "event": "cross-referenced",
                "actor": { "login": "octo-agent-beatriz[bot]" },
                "created_at": "2026-12-11T10:10:00Z",
                "source": {
                    "issue": {
                        "number": 73,
                        "body": format!("<!-- fabrica:trace v=1 issue=45 trace_id={trace_45} claimed_at=2026-12-11T09:52:00Z -->"),
                        "repository": { "full_name": "octo/demo" },
                        "pull_request": { "url": "https://api.github.com/repos/octo/demo/pulls/73" }
                    }
                }
            },
            {
                "node_id": "CE_missing_provenance_trace",
                "event": "cross-referenced",
                "actor": { "login": "someone" },
                "created_at": "2026-12-11T10:15:00Z",
                "source": {
                    "issue": {
                        "number": 74,
                        "body": format!("<!-- fabrica:trace v=1 issue=45 trace_id={trace_45} claimed_at=2026-12-11T09:53:00Z -->"),
                        "repository": { "full_name": "octo/demo" },
                        "pull_request": { "url": "https://api.github.com/repos/octo/demo/pulls/74" }
                    }
                }
            },
            {
                "node_id": "CE_closing_keyword_fallback",
                "event": "cross-referenced",
                "actor": { "login": "external-forker" },
                "created_at": "2026-12-11T10:20:00Z",
                "source": {
                    "issue": {
                        "number": 75,
                        "body": "Closes #45",
                        "repository": { "full_name": "octo/demo" },
                        "pull_request": { "url": "https://api.github.com/repos/octo/demo/pulls/75" }
                    }
                }
            }
        ])
        .to_string();

        let timeline_1 = serde_json::json!([
            {
                "node_id": "CE_backlog_trace",
                "event": "cross-referenced",
                "actor": { "login": "octo-agent-beatriz[bot]" },
                "created_at": "2026-12-11T10:25:00Z",
                "source": {
                    "issue": {
                        "number": 76,
                        "body": format!("<!-- fabrica:trace v=1 issue=1 trace_id={trace_1} claimed_at=2026-12-11T09:55:00Z -->"),
                        "repository": { "full_name": "octo/demo" },
                        "pull_request": { "url": "https://api.github.com/repos/octo/demo/pulls/76" }
                    }
                }
            }
        ])
        .to_string();

        let base_url = spawn_mock_server(move |req| {
            let (status, body) = if req.starts_with("GET /repos/octo/demo/issues/45/timeline") {
                ("200 OK", timeline_45.clone())
            } else if req.starts_with("GET /repos/octo/demo/issues/1/timeline") {
                ("200 OK", timeline_1.clone())
            } else if req.starts_with("GET /repos/octo/demo/pulls/71 ") {
                (
                    "200 OK",
                    r#"{"user":{"login":"octo-agent-carlos[bot]","type":"Bot"},"head":{"repo":{"full_name":"octo/demo"}},"base":{"repo":{"full_name":"octo/demo"}}}"#
                        .to_string(),
                )
            } else if req.starts_with("GET /repos/octo/demo/pulls/72 ") {
                (
                    "200 OK",
                    r#"{"user":{"login":"external-forker","type":"User"},"head":{"repo":{"full_name":"external-forker/demo"}},"base":{"repo":{"full_name":"octo/demo"}}}"#
                        .to_string(),
                )
            } else if req.starts_with("GET /repos/octo/demo/collaborators/external-forker/permission ") {
                ("200 OK", r#"{"permission":"read"}"#.to_string())
            } else if req.starts_with("GET /repos/octo/demo/pulls/73 ") {
                (
                    "200 OK",
                    r#"{"user":{"login":"octo-agent-beatriz[bot]","type":"Bot"},"head":{"repo":{"full_name":"octo-agent-beatriz/demo"}},"base":{"repo":{"full_name":"octo/demo"}}}"#
                        .to_string(),
                )
            } else if req.starts_with("GET /repos/octo/demo/pulls/76 ") {
                (
                    "200 OK",
                    r#"{"user":{"login":"octo-agent-beatriz[bot]","type":"Bot"},"head":{"repo":{"full_name":"octo/demo"}},"base":{"repo":{"full_name":"octo/demo"}}}"#
                        .to_string(),
                )
            } else {
                ("404 Not Found", r#"{"message":"Not Found"}"#.to_string())
            };
            format!(
                "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
        })
        .await;

        let client = HttpGitHubTimelineClient::from_read_only_token(
            SecretString::new("github_pat_readonly_trace_prov"),
            SecretRedactor::new(),
        )
        .unwrap()
        .with_api_base_url(base_url)
        .with_trusted_actor_policy(TrustedActorPolicy::new("", ["octo-agent-beatriz[bot]"]))
        .with_backlog_issue("octo/demo", 1);

        let ConditionalResponse::Modified { value, .. } = client
            .fetch_issue_timeline("octo/demo", 45, None)
            .await
            .unwrap()
        else {
            panic!("expected Modified response");
        };

        let value = value.events;
        assert_eq!(value.len(), 5);
        // 71: Non-fork PR with valid trace -> promoted to `connected`.
        assert_eq!(value[0].event_type, "connected");
        assert_eq!(value[0].pr_number, Some(71));
        // 72: Untrusted fork PR with valid trace -> rejected fail-closed!
        assert_eq!(value[1].event_type, "cross-referenced");
        assert_eq!(value[1].pr_number, None);
        // 73: Trusted-pool fork PR with valid trace -> promoted to `connected`.
        assert_eq!(value[2].event_type, "connected");
        assert_eq!(value[2].pr_number, Some(73));
        // 74: Provenance unavailable (404) -> trace not trusted; stays `cross-referenced`.
        assert_eq!(value[3].event_type, "cross-referenced");
        assert_eq!(value[3].pr_number, None);
        // 75: Authoritative closing keyword works without needing provenance lookup.
        assert_eq!(value[4].event_type, "connected");
        assert_eq!(value[4].pr_number, Some(75));

        // Backlog issue #1 must NOT be linked via `fabrica:trace`.
        let ConditionalResponse::Modified {
            value: backlog_events,
            ..
        } = client
            .fetch_issue_timeline("octo/demo", 1, None)
            .await
            .unwrap()
        else {
            panic!("expected Modified response for issue #1");
        };
        let backlog_events = backlog_events.events;
        assert_eq!(backlog_events.len(), 1);
        assert_eq!(backlog_events[0].event_type, "cross-referenced");
        assert_eq!(backlog_events[0].pr_number, None);
    }

    #[tokio::test]
    async fn fetch_issue_timeline_propagates_provenance_and_collaborator_auth_and_rate_limit_errors()
     {
        let trace_45 = fabrica_core::telemetry::compute_issue_trace_id("octo/demo", 45);
        let timeline_single = |pr_num: u64| {
            serde_json::json!([
                {
                    "node_id": format!("CE_pr_{pr_num}"),
                    "event": "cross-referenced",
                    "actor": { "login": "maintainer-bob" },
                    "created_at": "2026-12-11T10:00:00Z",
                    "source": {
                        "issue": {
                            "number": pr_num,
                            "body": format!("<!-- fabrica:trace v=1 issue=45 trace_id={trace_45} claimed_at=2026-12-11T09:50:00Z -->"),
                            "repository": { "full_name": "octo/demo" },
                            "pull_request": { "url": format!("https://api.github.com/repos/octo/demo/pulls/{pr_num}") }
                        }
                    }
                }
            ])
            .to_string()
        };

        let tl_pr_rl = timeline_single(81);
        let tl_pr_auth = timeline_single(82);
        let tl_collab_rl = timeline_single(83);
        let tl_collab_auth = timeline_single(84);

        let base_url = spawn_mock_server(move |req| {
            let (status, extra_headers, body) = if req
                .starts_with("GET /repos/octo/demo/issues/45/timeline")
            {
                ("200 OK", "ETag: W/\"tl-err\"\r\n", tl_pr_rl.clone())
            } else if req.starts_with("GET /repos/octo/demo/issues/46/timeline") {
                ("200 OK", "ETag: W/\"tl-err\"\r\n", tl_pr_auth.clone())
            } else if req.starts_with("GET /repos/octo/demo/issues/47/timeline") {
                ("200 OK", "ETag: W/\"tl-err\"\r\n", tl_collab_rl.clone())
            } else if req.starts_with("GET /repos/octo/demo/issues/48/timeline") {
                ("200 OK", "ETag: W/\"tl-err\"\r\n", tl_collab_auth.clone())
            } else if req.starts_with("GET /repos/octo/demo/pulls/81 ") {
                (
                    "429 Too Many Requests",
                    "Retry-After: 60\r\n",
                    r#"{"message":"rate limit exceeded"}"#.to_string(),
                )
            } else if req.starts_with("GET /repos/octo/demo/pulls/82 ") {
                (
                    "401 Unauthorized",
                    "",
                    r#"{"message":"Bad credentials"}"#.to_string(),
                )
            } else if req.starts_with("GET /repos/octo/demo/pulls/83 ") {
                (
                    "200 OK",
                    "",
                    r#"{"user":{"login":"rl-user","type":"User"},"head":{"repo":{"full_name":"rl-user/demo"}},"base":{"repo":{"full_name":"octo/demo"}}}"#
                        .to_string(),
                )
            } else if req.starts_with("GET /repos/octo/demo/pulls/84 ") {
                (
                    "200 OK",
                    "",
                    r#"{"user":{"login":"auth-user","type":"User"},"head":{"repo":{"full_name":"auth-user/demo"}},"base":{"repo":{"full_name":"octo/demo"}}}"#
                        .to_string(),
                )
            } else if req.starts_with("GET /repos/octo/demo/collaborators/rl-user/permission ") {
                (
                    "403 Forbidden",
                    "X-RateLimit-Remaining: 0\r\n",
                    r#"{"message":"API rate limit exceeded"}"#.to_string(),
                )
            } else if req.starts_with("GET /repos/octo/demo/collaborators/auth-user/permission ") {
                (
                    "403 Forbidden",
                    "",
                    r#"{"message":"Resource not accessible by integration"}"#.to_string(),
                )
            } else {
                ("404 Not Found", "", r#"{"message":"Not Found"}"#.to_string())
            };
            format!(
                "HTTP/1.1 {status}\r\nConnection: close\r\n{extra_headers}Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
        })
        .await;

        let client = HttpGitHubTimelineClient::from_read_only_token(
            SecretString::new("github_pat_readonly_err_prop"),
            SecretRedactor::new(),
        )
        .unwrap()
        .with_api_base_url(base_url);

        assert!(matches!(
            client.fetch_issue_timeline("octo/demo", 45, None).await,
            Err(GitHubTimelineClientError::RateLimited(_))
        ));
        assert!(matches!(
            client.fetch_issue_timeline("octo/demo", 46, None).await,
            Err(GitHubTimelineClientError::Auth(_))
        ));
        assert!(matches!(
            client.fetch_issue_timeline("octo/demo", 47, None).await,
            Err(GitHubTimelineClientError::RateLimited(_))
        ));
        assert!(matches!(
            client.fetch_issue_timeline("octo/demo", 48, None).await,
            Err(GitHubTimelineClientError::Auth(_))
        ));
    }

    #[tokio::test]
    async fn fetch_issue_timeline_transient_lookup_failure_prevents_etag_commit_and_recovers_on_unchanged_timeline()
     {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let trace_45 = fabrica_core::telemetry::compute_issue_trace_id("octo/demo", 45);
        let timeline_45 = serde_json::json!([
            {
                "node_id": "CE_non_fork_transient",
                "event": "cross-referenced",
                "actor": { "login": "octo-agent-carlos[bot]" },
                "created_at": "2026-12-11T10:00:00Z",
                "source": {
                    "issue": {
                        "number": 91,
                        "body": format!("<!-- fabrica:trace v=1 issue=45 trace_id={trace_45} claimed_at=2026-12-11T09:50:00Z -->"),
                        "repository": { "full_name": "octo/demo" },
                        "pull_request": { "url": "https://api.github.com/repos/octo/demo/pulls/91" }
                    }
                }
            },
            {
                "node_id": "CE_fork_collab_transient",
                "event": "cross-referenced",
                "actor": { "login": "maintainer-bob" },
                "created_at": "2026-12-11T10:05:00Z",
                "source": {
                    "issue": {
                        "number": 92,
                        "body": format!("<!-- fabrica:trace v=1 issue=45 trace_id={trace_45} claimed_at=2026-12-11T09:51:00Z -->"),
                        "repository": { "full_name": "octo/demo" },
                        "pull_request": { "url": "https://api.github.com/repos/octo/demo/pulls/92" }
                    }
                }
            }
        ])
        .to_string();

        let pr91_calls = Arc::new(AtomicUsize::new(0));
        let collab_calls = Arc::new(AtomicUsize::new(0));
        let pr91_calls_srv = Arc::clone(&pr91_calls);
        let collab_calls_srv = Arc::clone(&collab_calls);

        let base_url = spawn_mock_server(move |req| {
            if req.starts_with("GET /repos/octo/demo/issues/45/timeline") {
                if req.to_ascii_lowercase().contains("if-none-match: w/\"tl-unchanged-1\"") {
                    return "HTTP/1.1 304 Not Modified\r\nConnection: close\r\nContent-Length: 0\r\n\r\n".to_string();
                }
                return format!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nETag: W/\"tl-unchanged-1\"\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                    timeline_45.len(),
                    timeline_45
                );
            }
            if req.starts_with("POST /graphql ") {
                let empty = serde_json::json!({"closingIssuesReferences": {
                    "totalCount": 0, "pageInfo": {"hasNextPage": false}, "nodes": []
                }});
                let body = serde_json::json!({"data":{"repository":{"pr91":empty,"pr92":empty}}}).to_string();
                return format!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
            }
            if req.starts_with("GET /repos/octo/demo/pulls/91 ") {
                let n = pr91_calls_srv.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    let body = r#"{"message":"Service Unavailable"}"#;
                    return format!(
                        "HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    );
                }
                let body = r#"{"user":{"login":"octo-agent-carlos[bot]","type":"Bot"},"head":{"repo":{"full_name":"octo/demo"}},"base":{"repo":{"full_name":"octo/demo"}}}"#;
                return format!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
            }
            if req.starts_with("GET /repos/octo/demo/pulls/92 ") {
                let body = r#"{"user":{"login":"maintainer-bob","type":"User"},"head":{"repo":{"full_name":"maintainer-bob/demo"}},"base":{"repo":{"full_name":"octo/demo"}}}"#;
                return format!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
            }
            if req.starts_with("GET /repos/octo/demo/collaborators/maintainer-bob/permission ") {
                let n = collab_calls_srv.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    let body = r#"{"message":"Bad Gateway"}"#;
                    return format!(
                        "HTTP/1.1 502 Bad Gateway\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    );
                }
                let body = r#"{"permission":"write"}"#;
                return format!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
            }
            "HTTP/1.1 404 Not Found\r\nConnection: close\r\nContent-Length: 0\r\n\r\n".to_string()
        })
        .await;

        let client = HttpGitHubTimelineClient::from_read_only_token(
            SecretString::new("github_pat_readonly_transient_recovery"),
            SecretRedactor::new(),
        )
        .unwrap()
        .with_api_base_url(base_url);

        // Attempt 1: transient 503 on PR provenance lookup fails the timeline fetch so no
        // unlinked cross-reference or reusable ETag is committed.
        let mut cached_etag: Option<String> = None;
        assert!(matches!(
            client
                .fetch_issue_timeline("octo/demo", 45, cached_etag.as_deref())
                .await,
            Err(GitHubTimelineClientError::Request(_))
        ));
        assert_eq!(cached_etag, None);

        // Attempt 2: PR #91 succeeds, but collaborator lookup for fork PR #92 hits 502;
        // timeline fetch still fails without committing an ETag.
        assert!(matches!(
            client
                .fetch_issue_timeline("octo/demo", 45, cached_etag.as_deref())
                .await,
            Err(GitHubTimelineClientError::Request(_))
        ));
        assert_eq!(cached_etag, None);

        // Attempt 3: timeline on GitHub is unchanged (same ETag), both lookups succeed,
        // both PRs promote to `connected`, and the timeline ETag is now returned.
        let ConditionalResponse::Modified { value, etag } = client
            .fetch_issue_timeline("octo/demo", 45, cached_etag.as_deref())
            .await
            .unwrap()
        else {
            panic!("expected Modified response after transient failure recovery");
        };
        let value = value.events;
        assert_eq!(value.len(), 2);
        assert_eq!(value[0].event_type, "connected");
        assert_eq!(value[0].pr_number, Some(91));
        assert_eq!(value[1].event_type, "connected");
        assert_eq!(value[1].pr_number, Some(92));
        assert_eq!(etag.as_deref(), Some("W/\"tl-unchanged-1\""));
        cached_etag = etag;

        // Attempt 4: subsequent conditional poll with the committed ETag receives 304 Not Modified.
        assert_eq!(
            client
                .fetch_issue_timeline("octo/demo", 45, cached_etag.as_deref())
                .await
                .unwrap(),
            ConditionalResponse::NotModified
        );
    }
}
