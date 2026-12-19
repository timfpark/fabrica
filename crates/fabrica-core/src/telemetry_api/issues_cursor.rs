use super::{
    IssueLifecycleSummary, IssuesListResponse, IssuesQuery, IssuesSortMode, PaginationQuery,
    TelemetryStoreError,
};
use crate::config::validate_repo_slug;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

const VERSION: u8 = 1;

/// Pre-versioning formats accepted only by the stores that issued them.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum LegacyIssuesCursor {
    Delimited,
    Base64Json,
}

/// Decoded key for (effective recency DESC, repo ASC, issue number DESC).
/// Also the exact legacy PostgreSQL shape; never ignore a version or sort.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IssuesCursor {
    pub updated_at: DateTime<Utc>,
    pub repo: String,
    pub issue_number: i64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct VersionedCursor {
    version: u8,
    sort: IssuesSortMode,
    primary: DateTime<Utc>,
    repo: String,
    issue_number: i64,
}

fn invalid() -> TelemetryStoreError {
    TelemetryStoreError::Validation("invalid issue lifecycle cursor".into())
}

impl IssuesQuery {
    /// Validate the sort even on the first page, before any store reads.
    pub fn decode_cursor(
        &self,
        pagination: &PaginationQuery,
        legacy: LegacyIssuesCursor,
    ) -> Result<Option<IssuesCursor>, TelemetryStoreError> {
        if self.sort != IssuesSortMode::UpdatedDesc {
            return Err(TelemetryStoreError::Validation(format!(
                "unsupported issue lifecycle sort: {}",
                self.sort
            )));
        }
        let Some(raw) = pagination.cursor.as_deref() else {
            return Ok(None);
        };
        let key = if legacy == LegacyIssuesCursor::Delimited && raw.contains('|') {
            let (ts, rest) = raw.split_once('|').ok_or_else(invalid)?;
            let (repo, number) = rest.split_once('|').ok_or_else(invalid)?;
            IssuesCursor {
                updated_at: DateTime::parse_from_rfc3339(ts)
                    .map_err(|_| invalid())?
                    .to_utc(),
                repo: repo.into(),
                issue_number: number.parse().map_err(|_| invalid())?,
            }
        } else {
            let bytes = URL_SAFE_NO_PAD.decode(raw).map_err(|_| invalid())?;
            if !bytes.starts_with(b"{") {
                return Err(invalid());
            }
            match serde_json::from_slice::<VersionedCursor>(&bytes) {
                Ok(cursor) if cursor.version == VERSION && cursor.sort == self.sort => {
                    IssuesCursor {
                        updated_at: cursor.primary,
                        repo: cursor.repo,
                        issue_number: cursor.issue_number,
                    }
                }
                Err(_) if legacy == LegacyIssuesCursor::Base64Json => {
                    serde_json::from_slice(&bytes).map_err(|_| invalid())?
                }
                _ => return Err(invalid()),
            }
        };
        if key.issue_number <= 0
            || key.repo.trim() != key.repo
            || validate_repo_slug(&key.repo).is_err()
            || self
                .range
                .repo
                .as_ref()
                .is_some_and(|repo| repo != &key.repo)
        {
            return Err(invalid());
        }
        Ok(Some(key))
    }

    /// Trim the lookahead row and encode the last returned key at stored precision.
    pub fn finish_page(
        &self,
        mut issues: Vec<IssueLifecycleSummary>,
        limit: usize,
    ) -> Result<IssuesListResponse, TelemetryStoreError> {
        let has_more = issues.len() > limit;
        issues.truncate(limit);
        let next_cursor = if let Some(last) = issues.last().filter(|_| has_more) {
            let cursor = VersionedCursor {
                version: VERSION,
                sort: self.sort,
                primary: last.effective_recency_at(),
                repo: last.repo.clone(),
                issue_number: i64::try_from(last.issue_number).map_err(|_| invalid())?,
            };
            let bytes = serde_json::to_vec(&cursor)
                .map_err(|e| TelemetryStoreError::Query(format!("encoding issues cursor: {e}")))?;
            Some(URL_SAFE_NO_PAD.encode(bytes))
        } else {
            None
        };
        Ok(IssuesListResponse {
            issues,
            next_cursor,
        })
    }
}
