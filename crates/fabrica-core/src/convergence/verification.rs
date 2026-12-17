use super::{PrReview, PrReviewThread, is_valid_sha40};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};

/// REST supplies the owning review and original location even for outdated threads.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ReviewCommentSource {
    pub id: u64,
    pub node_id: String,
    pub pull_request_review_id: u64,
    pub original_commit_id: String,
    pub path: String,
    pub original_line: Option<u32>,
    pub body: String,
    pub in_reply_to_id: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewTarget {
    pub review_id: u64,
    pub finding_id: String,
    pub source: String,
}

/// Join the two native inventories by node ID, never by author, timestamp or resolution.
/// In particular, GraphQL's first 50 comments must not silently lose later replies.
pub fn build_review_targets(
    active: &[&PrReview],
    threads: &[PrReviewThread],
    comments: &[ReviewCommentSource],
    head: &str,
) -> Result<Vec<ReviewTarget>, &'static str> {
    let mut sources = BTreeMap::new();
    let mut ids = BTreeSet::new();
    for source in comments {
        if source.id == 0
            || !ids.insert(source.id)
            || source.node_id.is_empty()
            || sources.insert(&source.node_id, source).is_some()
        {
            return Err("Missing or duplicate review comment identity.");
        }
    }
    let mut targets = Vec::new();
    let mut anchored = BTreeSet::new();
    let mut thread_ids = BTreeSet::new();
    for thread in threads {
        if thread.id.is_empty() || !thread_ids.insert(&thread.id) || thread.comments.is_empty() {
            return Err("Missing or ambiguous review thread.");
        }
        let mut root = None;
        for comment in &thread.comments {
            let source = sources
                .remove(&comment.id)
                .ok_or("Unmatched review comment.")?;
            if source.body.trim().is_empty()
                || comment.body != source.body
                || comment.database_id.is_some_and(|id| id != source.id)
                || thread.path.as_ref() != Some(&source.path)
                || source.in_reply_to_id != root
                || comment.author.is_empty()
                || comment.author == "unknown"
            {
                return Err("Incomplete or inconsistent review thread.");
            }
            root.get_or_insert(source.id);
            let Some(review) = active
                .iter()
                .find(|r| r.id == source.pull_request_review_id)
            else {
                continue;
            };
            if !comment.author.eq_ignore_ascii_case(&review.author)
                || review.commit_id.as_ref() != Some(&source.original_commit_id)
            {
                return Err("Review comment author or original commit mismatch.");
            }
            if comment.body.starts_with("**[non-blocking]**") {
                continue;
            }
            let line = source
                .original_line
                .filter(|&n| n > 0)
                .ok_or("Missing original finding line.")?;
            if source.path.trim().is_empty()
                || source.in_reply_to_id.is_some()
                || comment
                    .body
                    .strip_prefix("**[blocking]**")
                    .is_none_or(|text| text.trim().is_empty())
            {
                return Err("Cannot identify the original inline finding.");
            }
            anchored.insert(review.id);
            targets.push(ReviewTarget {
                review_id: review.id,
                finding_id: format!("comment:{}", source.id),
                source: format!(
                    "@{} on {}, thread {} at {}:{line} (outdated={})",
                    review.author,
                    source.original_commit_id,
                    thread.id,
                    source.path,
                    thread.is_outdated
                ),
            });
        }
    }
    if !sources.is_empty() {
        return Err("Missing review thread or truncated replies.");
    }
    let mut review_ids = BTreeSet::new();
    for review in active {
        let sha = review
            .commit_id
            .as_deref()
            .ok_or("Missing original review commit.")?;
        if review.id == 0
            || !review_ids.insert(review.id)
            || review.submitted_at.is_none()
            || !is_valid_sha40(sha)
            || !is_valid_sha40(head)
            || sha.eq_ignore_ascii_case(head)
        {
            return Err("Expected a unique submitted review on an earlier commit.");
        }
        // Top-level prose can carry additional objections alongside inline or folded findings.
        for (index, line) in review.body.trim().lines().enumerate() {
            let text = line.trim();
            if text.is_empty() || text == "## Findings" || text.starts_with("- **[non-blocking]**")
            {
                continue;
            }
            if let Some(folded) = text.strip_prefix("- **[blocking]**") {
                if !folded.trim_start().starts_with('`')
                    || folded
                        .split_once("`:")
                        .is_none_or(|(_, detail)| detail.trim().is_empty())
                {
                    return Err("Incomplete folded finding.");
                }
                anchored.insert(review.id);
            }
            targets.push(ReviewTarget {
                review_id: review.id,
                finding_id: format!("body:{}", index + 1),
                source: format!(
                    "@{} on {sha}, review body line {}: {text}",
                    review.author,
                    index + 1
                ),
            });
        }
        if !anchored.contains(&review.id) {
            return Err("No attributable blocking finding for active change request.");
        }
    }
    Ok(targets)
}
