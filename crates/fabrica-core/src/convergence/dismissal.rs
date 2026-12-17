use super::{PrReview, latest_decisive_peer_reviews};
use crate::attempt::is_valid_sha40;
use crate::backlog::is_valid_github_login;
use crate::marker::TrustedActorPolicy;

/// Both review IDs are immutable REST database IDs, never positions in a review list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewDismissalRequest {
    pub review_id: u64,
    pub original_reviewer: String,
    pub review_sha: String,
    pub approval_id: u64,
    pub substitute_reviewer: String,
    pub head_sha: String,
    pub reason: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewDismissalOutcome {
    /// A fresh read after the attempt confirmed the exact target is dismissed.
    Verified,
    AlreadySuperseded,
    Stale,
    DeniedOrUnsupported {
        status_code: Option<u16>,
    },
    /// The write may have landed. Never retry without a new complete read.
    Unknown,
}

/// Evidence from one complete, uncached PR and review snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewDismissalState {
    Actionable,
    Dismissed,
    Superseded,
    Stale,
}

impl ReviewDismissalRequest {
    pub fn audit_message(&self, policy: &TrustedActorPolicy) -> Result<String, &'static str> {
        if self.review_id == 0 || self.approval_id == 0 || self.review_id == self.approval_id {
            return Err("expected two distinct positive review IDs");
        }
        if !is_valid_sha40(&self.review_sha) || !is_valid_sha40(&self.head_sha) {
            return Err("expected full review and head commit SHAs");
        }
        if self
            .original_reviewer
            .eq_ignore_ascii_case(&self.substitute_reviewer)
            || [&self.original_reviewer, &self.substitute_reviewer]
                .iter()
                .any(|login| !is_valid_github_login(login) || !policy.is_in_trusted_pool(login))
        {
            return Err("expected two distinct trusted pool reviewers");
        }
        if self.reason.trim().is_empty() || self.reason.chars().any(char::is_control) {
            return Err("expected a nonempty single-line dismissal reason");
        }
        Ok(format!(
            "Fabrica: {} change request {} on {} superseded by {} approval {} on verified head {}. Reason: {}",
            self.original_reviewer,
            self.review_id,
            self.review_sha,
            self.substitute_reviewer,
            self.approval_id,
            self.head_sha,
            self.reason.trim()
        ))
    }

    pub fn inspect(
        &self,
        pr_author: &str,
        head: &str,
        reviews: &[PrReview],
    ) -> ReviewDismissalState {
        use ReviewDismissalState::{Actionable, Dismissed, Stale, Superseded};

        if head != self.head_sha || pr_author.trim().is_empty() {
            return Stale;
        }
        let mut seen = std::collections::BTreeSet::new();
        for review in reviews {
            if review.id == 0
                || !seen.insert(review.id)
                || (super::is_decisive_review_state(&review.state)
                    && (review.author.trim().is_empty() || review.submitted_at.is_none()))
            {
                return Stale;
            }
        }
        let Some(target) = reviews.iter().find(|r| r.id == self.review_id) else {
            return Stale;
        };
        if !target.author.eq_ignore_ascii_case(&self.original_reviewer)
            || target.commit_id.as_deref() != Some(&self.review_sha)
            || !matches!(target.state.as_str(), "CHANGES_REQUESTED" | "DISMISSED")
        {
            return Stale;
        }
        let latest = latest_decisive_peer_reviews(pr_author, reviews);
        let Some(original) = latest.get(&self.original_reviewer.to_ascii_lowercase()) else {
            return Stale;
        };
        if original.id != target.id {
            return match original.state.as_str() {
                "APPROVED" | "DISMISSED" => Superseded,
                _ => Stale,
            };
        }
        let Some(approval) = latest.get(&self.substitute_reviewer.to_ascii_lowercase()) else {
            return Stale;
        };
        if approval.id != self.approval_id
            || approval.state != "APPROVED"
            || approval.commit_id.as_deref() != Some(&self.head_sha)
            || (approval.submitted_at, approval.id) <= (target.submitted_at, target.id)
        {
            return Stale;
        }
        if target.state == "DISMISSED" {
            Dismissed
        } else {
            Actionable
        }
    }
}
