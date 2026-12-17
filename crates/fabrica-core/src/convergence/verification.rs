use super::{PrReview, PrReviewThread, is_valid_sha40};
use crate::markdown::{MarkdownFence, detect_opening_fence};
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
        let folded_blocker = append_body_targets(review, sha, &mut targets)?;
        if !folded_blocker && !anchored.contains(&review.id) {
            return Err("No attributable blocking finding for active change request.");
        }
    }
    Ok(targets)
}

fn append_body_targets(
    review: &PrReview,
    sha: &str,
    targets: &mut Vec<ReviewTarget>,
) -> Result<bool, &'static str> {
    let lines: Vec<_> = review.body.trim().lines().collect();
    let mut in_findings = false;
    let mut folded_blocker = false;
    let mut index = 0;
    while index < lines.len() {
        let start = index;
        let line = lines[start];
        index += 1;
        if line.trim().is_empty() {
            continue;
        }
        if line.starts_with("## ") {
            in_findings = line.trim_end() == "## Findings";
            if in_findings {
                continue;
            }
        }
        if in_findings {
            let blocking = line.strip_prefix("- **[blocking]**");
            let note = line.strip_prefix("- **[non-blocking]**");
            if let Some(item) = blocking.or(note) {
                let (_, detail) = item
                    .trim_start()
                    .strip_prefix('`')
                    .and_then(|s| s.split_once("`:"))
                    .ok_or("Incomplete folded finding.")?;
                index = folded_finding_end(&lines, index, detail)?;
                if note.is_some() {
                    continue;
                }
                folded_blocker = true;
            }
        }
        // Top-level prose can carry additional objections alongside folded findings.
        let number = start + 1;
        let text = lines[start..index].join("\n");
        targets.push(ReviewTarget {
            review_id: review.id,
            finding_id: format!("body:{number}"),
            source: format!(
                "@{} on {sha}, review body line {number}: {}",
                review.author,
                text.trim()
            ),
        });
    }
    Ok(folded_blocker)
}

fn folded_finding_end(
    lines: &[&str],
    mut index: usize,
    detail: &str,
) -> Result<usize, &'static str> {
    let mut has_comment = !detail.trim().is_empty();
    let mut fence: Option<(MarkdownFence, &str)> = None;
    while let Some(&line) = lines.get(index) {
        // The renderer indents replacement blocks by four spaces, but a comment
        // or suggestion starting with a fence opens it at column zero.
        if let Some((open, indent)) = fence {
            if line
                .strip_prefix(indent)
                .is_some_and(|s| open.is_closed_by(s))
            {
                fence = None;
            } else {
                has_comment |= !line.trim().is_empty();
            }
        } else if let Some(open) = detect_opening_fence(line) {
            fence = Some((open, ""));
        } else if let Some(open) = line.strip_prefix("    ").and_then(detect_opening_fence) {
            fence = Some((open, "    "));
        } else if !line.trim().is_empty() {
            if !line.starts_with("  ") {
                break;
            }
            if !has_comment && line.starts_with("  - ") {
                return Err("Incomplete folded finding.");
            }
            has_comment = true;
        }
        index += 1;
    }
    if !has_comment || fence.is_some() {
        return Err("Incomplete folded finding.");
    }
    Ok(index)
}
