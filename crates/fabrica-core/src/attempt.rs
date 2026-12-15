use crate::markdown::{MarkdownFence, detect_opening_fence};
use chrono::{DateTime, SecondsFormat, Utc};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::LazyLock;

pub const ATTEMPT_MARKER_VERSION: u32 = 1;
pub const TRACE_ANCHOR_VERSION: u32 = 1;
pub const NEEDS_HUMAN_LABEL: &str = "needs-human";

static ATTEMPT_LINE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^[ \t]*<!-- fabrica:attempt ([a-z][a-z0-9_]*=[A-Za-z0-9._:@/#\[\]-]+(?: [a-z][a-z0-9_]*=[A-Za-z0-9._:@/#\[\]-]+)*) -->[ \t]*$",
    )
    .expect("valid regex")
});

static TRACE_LINE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^[ \t]*<!-- fabrica:trace ([a-z][a-z0-9_]*=[A-Za-z0-9._:@/-]+(?: [a-z][a-z0-9_]*=[A-Za-z0-9._:@/-]+)*) -->[ \t]*$",
    )
    .expect("valid regex")
});

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttemptType {
    CiFix,
    Sync,
    ReviewFailure,
    Feedback,
}

impl AttemptType {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CiFix => "ci_fix",
            Self::Sync => "sync",
            Self::ReviewFailure => "review_failure",
            Self::Feedback => "feedback",
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "ci_fix" => Some(Self::CiFix),
            "sync" => Some(Self::Sync),
            "review_failure" => Some(Self::ReviewFailure),
            "feedback" => Some(Self::Feedback),
            _ => None,
        }
    }
}

impl fmt::Display for AttemptType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AttemptMarker {
    pub v: u32,
    pub attempt_type: AttemptType,
    pub count: u32,
    pub head: String,
    pub from: Option<String>,
    pub agent: Option<String>,
    pub at: Option<DateTime<Utc>>,
    pub credits: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MarkerError {
    #[error("invalid marker version {0} (expected {ATTEMPT_MARKER_VERSION})")]
    InvalidVersion(u32),

    #[error("attempt count must be >= 1")]
    InvalidCount,

    #[error("issue number must be >= 1")]
    InvalidIssue,

    #[error("commit SHA '{0}' must be exactly 40 lowercase hex characters")]
    InvalidSha(String),

    #[error("credits must be a finite non-negative number")]
    InvalidCredits,

    #[error("invalid token value for '{field}': '{value}'")]
    InvalidFieldValue { field: &'static str, value: String },
}

impl AttemptMarker {
    /// Formats the canonical single-line HTML comment in ADR 0003 key order:
    /// `v`, `type`, `count`, `head`, `from`, `agent`, `at`, `credits`.
    pub fn format_comment_line(&self) -> Result<String, MarkerError> {
        if self.v != ATTEMPT_MARKER_VERSION {
            return Err(MarkerError::InvalidVersion(self.v));
        }
        if self.count == 0 {
            return Err(MarkerError::InvalidCount);
        }
        if !is_valid_sha40(&self.head) {
            return Err(MarkerError::InvalidSha(self.head.clone()));
        }
        if let Some(from) = &self.from
            && !is_valid_sha40(from)
        {
            return Err(MarkerError::InvalidSha(from.clone()));
        }
        if let Some(agent) = &self.agent
            && !is_valid_marker_value(agent)
        {
            return Err(MarkerError::InvalidFieldValue {
                field: "agent",
                value: agent.clone(),
            });
        }
        if let Some(credits) = self.credits
            && (!credits.is_finite() || credits < 0.0)
        {
            return Err(MarkerError::InvalidCredits);
        }

        let mut parts = vec![
            format!("v={}", self.v),
            format!("type={}", self.attempt_type.as_str()),
            format!("count={}", self.count),
            format!("head={}", self.head),
        ];
        if let Some(from) = &self.from {
            parts.push(format!("from={from}"));
        }
        if let Some(agent) = &self.agent {
            parts.push(format!("agent={agent}"));
        }
        if let Some(at) = &self.at {
            parts.push(format!(
                "at={}",
                at.to_rfc3339_opts(SecondsFormat::Secs, true)
            ));
        }
        if let Some(credits) = self.credits {
            parts.push(format!("credits={}", format_credits(credits)));
        }

        Ok(format!("<!-- fabrica:attempt {} -->", parts.join(" ")))
    }
}

/// Lightweight PR body trace anchor defined in ADR 0003 Section 5.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraceAnchor {
    pub v: u32,
    pub issue: u64,
    pub trace_id: String,
    pub claimed_at: DateTime<Utc>,
}

impl TraceAnchor {
    pub fn format_comment_line(&self) -> Result<String, MarkerError> {
        if self.v != TRACE_ANCHOR_VERSION {
            return Err(MarkerError::InvalidVersion(self.v));
        }
        if self.issue == 0 {
            return Err(MarkerError::InvalidIssue);
        }
        if !is_valid_trace_id(&self.trace_id) {
            return Err(MarkerError::InvalidFieldValue {
                field: "trace_id",
                value: self.trace_id.clone(),
            });
        }
        Ok(format!(
            "<!-- fabrica:trace v={} issue={} trace_id={} claimed_at={} -->",
            self.v,
            self.issue,
            self.trace_id,
            self.claimed_at.to_rfc3339_opts(SecondsFormat::Secs, true)
        ))
    }
}

/// Strips Markdown fenced code blocks (triple backticks ```` ``` ```` or tildes `~~~`)
/// so quoted examples inside comments cannot spoof attempt or trace markers.
pub fn strip_fenced_code_blocks(markdown: &str) -> String {
    let mut out = String::with_capacity(markdown.len());
    let mut active_fence: Option<MarkdownFence> = None;

    for raw_line in markdown.lines() {
        if let Some(fence) = active_fence {
            if fence.is_closed_by(raw_line) {
                active_fence = None;
            }
            continue;
        }

        if let Some(fence) = detect_opening_fence(raw_line) {
            active_fence = Some(fence);
            continue;
        }

        out.push_str(raw_line);
        out.push('\n');
    }

    out
}

/// Parses all valid `fabrica:attempt` markers from a comment body after stripping code fences.
/// Unknown marker `type` values and unknown keys are ignored for forward compatibility.
pub fn parse_attempt_markers(body: &str) -> Vec<AttemptMarker> {
    let cleaned = strip_fenced_code_blocks(body);
    let mut markers = Vec::new();

    for line in cleaned.lines() {
        let Some(caps) = ATTEMPT_LINE_RE.captures(line) else {
            continue;
        };
        let kv_str = caps.get(1).expect("group 1").as_str();
        if let Some(marker) = parse_attempt_kv(kv_str) {
            markers.push(marker);
        }
    }

    markers
}

/// Parses the first valid `fabrica:trace` anchor from a PR body after stripping code fences.
pub fn parse_trace_anchor(body: &str) -> Option<TraceAnchor> {
    let cleaned = strip_fenced_code_blocks(body);

    for line in cleaned.lines() {
        let Some(caps) = TRACE_LINE_RE.captures(line) else {
            continue;
        };
        let kv_str = caps.get(1).expect("group 1").as_str();
        let pairs = parse_kv_pairs(kv_str);

        let v = match pairs.get("v") {
            Some(raw) => raw.parse::<u32>().ok()?,
            None => TRACE_ANCHOR_VERSION,
        };
        if v != TRACE_ANCHOR_VERSION {
            continue;
        }
        let issue = pairs.get("issue")?.parse::<u64>().ok()?;
        if issue == 0 {
            continue;
        }
        let trace_id = pairs.get("trace_id")?;
        if !is_valid_trace_id(trace_id) {
            continue;
        }
        let claimed_at = DateTime::parse_from_rfc3339(pairs.get("claimed_at")?)
            .ok()?
            .with_timezone(&Utc);
        return Some(TraceAnchor {
            v,
            issue,
            trace_id: (*trace_id).to_string(),
            claimed_at,
        });
    }
    None
}

fn parse_kv_pairs(kv_str: &str) -> BTreeMap<&str, &str> {
    let mut map = BTreeMap::new();
    for token in kv_str.split(' ') {
        if let Some((k, v)) = token.split_once('=') {
            map.insert(k, v);
        }
    }
    map
}

fn parse_attempt_kv(kv_str: &str) -> Option<AttemptMarker> {
    let pairs = parse_kv_pairs(kv_str);
    if pairs.values().any(|v| v.contains("--")) {
        return None;
    }

    let v = match pairs.get("v") {
        Some(raw) => raw.parse::<u32>().ok()?,
        None => ATTEMPT_MARKER_VERSION,
    };
    if v != ATTEMPT_MARKER_VERSION {
        return None;
    }

    // Forward-compatibility: ignore unrecognized type values.
    let attempt_type = AttemptType::parse(pairs.get("type")?)?;

    let count = pairs.get("count")?.parse::<u32>().ok()?;
    if count == 0 {
        return None;
    }

    let head = *pairs.get("head")?;
    if !is_valid_sha40(head) {
        return None;
    }

    let from = match pairs.get("from") {
        Some(raw) => {
            if !is_valid_sha40(raw) {
                return None;
            }
            Some((*raw).to_string())
        }
        None => None,
    };

    let agent = pairs.get("agent").map(|s| (*s).to_string());

    let at = match pairs.get("at") {
        Some(raw) => Some(DateTime::parse_from_rfc3339(raw).ok()?.with_timezone(&Utc)),
        None => None,
    };

    let credits = match pairs.get("credits") {
        Some(raw) => {
            let val = raw.parse::<f64>().ok()?;
            if !val.is_finite() || val < 0.0 {
                return None;
            }
            Some(val)
        }
        None => None,
    };

    Some(AttemptMarker {
        v,
        attempt_type,
        count,
        head: head.to_string(),
        from,
        agent,
        at,
        credits,
    })
}

/// Author association on a PR conversation comment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum AuthorAssociation {
    Owner,
    Member,
    Collaborator,
    Contributor,
    FirstTimeContributor,
    FirstTimer,
    Mannequin,
    None,
}

impl AuthorAssociation {
    pub const fn is_trusted_reviewer(self) -> bool {
        matches!(self, Self::Owner | Self::Member | Self::Collaborator)
    }
}

/// Top-level PR conversation comment input for ADR 0003 attempt counting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrConversationComment {
    pub id: String,
    pub author_login: String,
    pub author_association: AuthorAssociation,
    pub created_at: DateTime<Utc>,
    pub body: String,
}

/// Timeline `unlabeled` event for `needs-human` retry-window reset detection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NeedsHumanUnlabelEvent {
    pub label: String,
    pub actor_login: String,
    pub actor_has_write_permission: bool,
    pub created_at: DateTime<Utc>,
}

/// Effective deduplicated attempt counts for a PR after applying author filtering,
/// `needs-human` reset windowing, and SHA/comment deduplication (ADR 0003 Section 4).
#[derive(Debug, Clone, PartialEq)]
pub struct PrAttemptCounts {
    pub ci_fix_attempts: u32,
    pub sync_attempts: u32,
    pub review_failures: u32,
    pub feedback_attempts: u32,
    pub reset_at: Option<DateTime<Utc>>,
    pub cumulative_credits: f64,
}

/// Computes `ci_fix_attempts`, `sync_attempts`, `review_failures`, `feedback_attempts`, and
/// cumulative `credits` across top-level PR comments according to ADR 0003 Section 4.
pub fn compute_pr_attempt_counts(
    pr_author: &str,
    current_head_sha: &str,
    comments: &[PrConversationComment],
    timeline_events: &[NeedsHumanUnlabelEvent],
    bot_exclusions: &[String],
) -> PrAttemptCounts {
    let reset_at = timeline_events
        .iter()
        .filter(|ev| ev.label == NEEDS_HUMAN_LABEL)
        .filter(|ev| !ev.actor_login.eq_ignore_ascii_case(pr_author))
        .filter(|ev| ev.actor_has_write_permission)
        .filter(|ev| {
            !bot_exclusions
                .iter()
                .any(|bot| bot.eq_ignore_ascii_case(&ev.actor_login))
        })
        .map(|ev| ev.created_at)
        .max();

    let mut ordered: Vec<&PrConversationComment> = comments.iter().collect();
    ordered.sort_by_key(|c| c.created_at);

    let mut ci_fix_heads: BTreeSet<String> = BTreeSet::new();
    let mut sync_heads: BTreeSet<String> = BTreeSet::new();
    let mut review_failure_comment_ids: BTreeSet<String> = BTreeSet::new();
    let mut feedback_comment_ids: BTreeSet<String> = BTreeSet::new();
    let mut cumulative_credits = 0.0_f64;

    for comment in ordered {
        let in_active_window = reset_at.is_none_or(|reset| comment.created_at > reset);
        let markers = parse_attempt_markers(&comment.body);

        for marker in markers {
            let is_author = comment.author_login.eq_ignore_ascii_case(pr_author);
            let authorized = match marker.attempt_type {
                AttemptType::CiFix | AttemptType::Sync | AttemptType::Feedback => is_author,
                AttemptType::ReviewFailure => {
                    !is_author && comment.author_association.is_trusted_reviewer()
                }
            };
            if !authorized {
                continue;
            }

            // Cumulative per-issue credits span the entire PR lifetime (even across human resets).
            if let Some(c) = marker.credits {
                cumulative_credits += c;
            }

            if !in_active_window {
                continue;
            }

            match marker.attempt_type {
                AttemptType::CiFix => {
                    ci_fix_heads.insert(marker.head);
                }
                AttemptType::Sync => {
                    sync_heads.insert(marker.head);
                }
                AttemptType::ReviewFailure => {
                    if marker.head == current_head_sha {
                        review_failure_comment_ids.insert(comment.id.clone());
                    }
                }
                AttemptType::Feedback => {
                    feedback_comment_ids.insert(comment.id.clone());
                }
            }
        }
    }

    PrAttemptCounts {
        ci_fix_attempts: u32::try_from(ci_fix_heads.len()).unwrap_or(u32::MAX),
        sync_attempts: u32::try_from(sync_heads.len()).unwrap_or(u32::MAX),
        review_failures: u32::try_from(review_failure_comment_ids.len()).unwrap_or(u32::MAX),
        feedback_attempts: u32::try_from(feedback_comment_ids.len()).unwrap_or(u32::MAX),
        reset_at,
        cumulative_credits,
    }
}

/// Returns the latest server-authored GitHub comment `created_at` timestamp among comments
/// posted by `pr_author` containing a valid `type=feedback` `AttemptMarker` within the active
/// `needs-human` reset window (`reset_at.is_none_or(|reset| comment.created_at > reset)`).
pub fn latest_author_feedback_marker_at(
    pr_author: &str,
    comments: &[PrConversationComment],
    reset_at: Option<DateTime<Utc>>,
) -> Option<DateTime<Utc>> {
    latest_author_attempt_marker_matching(pr_author, comments, reset_at, |t| {
        t == AttemptType::Feedback
    })
}

/// Returns the latest server-authored GitHub comment `created_at` timestamp among comments
/// posted by `pr_author` containing any valid author-owned `AttemptMarker`
/// (`feedback`, `ci_fix`, or `sync`) within the active `needs-human` reset window.
pub fn latest_author_attempt_marker_at(
    pr_author: &str,
    comments: &[PrConversationComment],
    reset_at: Option<DateTime<Utc>>,
) -> Option<DateTime<Utc>> {
    latest_author_attempt_marker_matching(pr_author, comments, reset_at, |t| {
        matches!(
            t,
            AttemptType::Feedback | AttemptType::CiFix | AttemptType::Sync
        )
    })
}

fn latest_author_attempt_marker_matching<F>(
    pr_author: &str,
    comments: &[PrConversationComment],
    reset_at: Option<DateTime<Utc>>,
    matches_type: F,
) -> Option<DateTime<Utc>>
where
    F: Fn(AttemptType) -> bool,
{
    let pr_author_trimmed = pr_author.trim();
    if pr_author_trimmed.is_empty() {
        return None;
    }

    comments
        .iter()
        .filter(|comment| {
            comment
                .author_login
                .trim()
                .eq_ignore_ascii_case(pr_author_trimmed)
        })
        .filter(|comment| reset_at.is_none_or(|reset| comment.created_at > reset))
        .filter(|comment| {
            parse_attempt_markers(&comment.body)
                .into_iter()
                .any(|marker| matches_type(marker.attempt_type))
        })
        .map(|comment| comment.created_at)
        .max()
}

pub fn is_valid_sha40(s: &str) -> bool {
    s.len() == 40
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn is_valid_trace_id(s: &str) -> bool {
    s.len() == 32
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        && s.bytes().any(|b| b != b'0')
}

pub fn is_valid_marker_value(s: &str) -> bool {
    !s.is_empty()
        && !s.contains("--")
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'.' | b'_' | b':' | b'@' | b'/' | b'#' | b'[' | b']' | b'-'
                )
        })
}

fn format_credits(credits: f64) -> String {
    let rounded = (credits * 1000.0).round() / 1000.0;
    let formatted = format!("{rounded:.3}");
    let trimmed = formatted.trim_end_matches('0').trim_end_matches('.');
    trimmed.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA_A: &str = "0123456789abcdef0123456789abcdef01234567";
    const SHA_B: &str = "fedcba9876543210fedcba9876543210fedcba98";
    const SHA_C: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn ts(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    #[test]
    fn attempt_marker_roundtrips_canonical_order_and_accepts_reordered_keys() {
        let marker = AttemptMarker {
            v: 1,
            attempt_type: AttemptType::CiFix,
            count: 2,
            head: SHA_A.to_string(),
            from: Some(SHA_B.to_string()),
            agent: Some("agent-alpha".to_string()),
            at: Some(ts("2026-12-09T18:30:00Z")),
            credits: Some(1.75),
        };
        let line = marker.format_comment_line().unwrap();
        assert_eq!(
            line,
            format!(
                "<!-- fabrica:attempt v=1 type=ci_fix count=2 head={SHA_A} from={SHA_B} agent=agent-alpha at=2026-12-09T18:30:00Z credits=1.75 -->"
            )
        );
        assert_eq!(parse_attempt_markers(&line), vec![marker]);

        // Reordered keys, omitted `v` (defaults to 1), unknown future key ignored
        let minimal = format!(
            "  <!-- fabrica:attempt head={SHA_A} future_key=ok count=1 type=sync -->  \n\
             <!-- fabrica:attempt v=1 type=future_type count=1 head={SHA_A} -->"
        );
        let parsed = parse_attempt_markers(&minimal);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].v, 1);
        assert_eq!(parsed[0].attempt_type, AttemptType::Sync);
    }

    #[test]
    fn code_fence_stripping_blocks_quoted_backtick_and_tilde_markers() {
        let body = format!(
            "Example:\n```html\n<!-- fabrica:attempt v=1 type=ci_fix count=1 head={SHA_A} -->\n```\n\
             ~~~\n<!-- fabrica:attempt v=1 type=sync count=1 head={SHA_B} -->\n~~~\n\
             <!-- fabrica:attempt v=1 type=ci_fix count=1 head={SHA_C} -->"
        );
        let parsed = parse_attempt_markers(&body);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].head, SHA_C);
    }

    #[test]
    fn code_fence_stripping_enforces_commonmark_three_space_indent_limit() {
        // 4-space indented backticks are not a CommonMark opening fence, so a subsequent
        // real marker outside any fence must NOT be swallowed.
        let body = format!(
            "    ```html\n\
             <!-- fabrica:attempt v=1 type=ci_fix count=1 head={SHA_C} -->\n"
        );
        let parsed = parse_attempt_markers(&body);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].head, SHA_C);
    }

    #[test]
    fn author_filter_sha_dedup_and_needs_human_reset_work_per_adr_0003() {
        let comments = vec![
            // Before reset: should be excluded from retry counts after human removes needs-human,
            // but credits still accumulate across the issue lifetime.
            PrConversationComment {
                id: "c1".to_string(),
                author_login: "agent-author".to_string(),
                author_association: AuthorAssociation::Member,
                created_at: ts("2026-12-10T10:00:00Z"),
                body: format!(
                    "<!-- fabrica:attempt v=1 type=ci_fix count=1 head={SHA_A} credits=2.5 -->"
                ),
            },
            // Spoofed ci_fix by non-author: ignored completely
            PrConversationComment {
                id: "c2".to_string(),
                author_login: "random-user".to_string(),
                author_association: AuthorAssociation::None,
                created_at: ts("2026-12-10T12:00:00Z"),
                body: format!(
                    "<!-- fabrica:attempt v=1 type=ci_fix count=1 head={SHA_B} credits=99.0 -->"
                ),
            },
            // Duplicate ci_fix for same SHA_B after reset: counted once
            PrConversationComment {
                id: "c3".to_string(),
                author_login: "agent-author".to_string(),
                author_association: AuthorAssociation::Member,
                created_at: ts("2026-12-10T12:05:00Z"),
                body: format!(
                    "<!-- fabrica:attempt v=1 type=ci_fix count=1 head={SHA_B} credits=1.0 -->"
                ),
            },
            PrConversationComment {
                id: "c4".to_string(),
                author_login: "agent-author".to_string(),
                author_association: AuthorAssociation::Member,
                created_at: ts("2026-12-10T12:06:00Z"),
                body: format!("<!-- fabrica:attempt v=1 type=ci_fix count=2 head={SHA_B} -->"),
            },
            // Sync attempt after reset
            PrConversationComment {
                id: "c5".to_string(),
                author_login: "agent-author".to_string(),
                author_association: AuthorAssociation::Member,
                created_at: ts("2026-12-10T12:10:00Z"),
                body: format!("<!-- fabrica:attempt v=1 type=sync count=1 head={SHA_C} -->"),
            },
            // Review failure by peer on old head SHA_A -> ignored for current head SHA_C
            PrConversationComment {
                id: "c6".to_string(),
                author_login: "agent-peer".to_string(),
                author_association: AuthorAssociation::Collaborator,
                created_at: ts("2026-12-10T12:11:00Z"),
                body: format!(
                    "<!-- fabrica:attempt v=1 type=review_failure count=1 head={SHA_A} -->"
                ),
            },
            // Review failure by trusted peer on current head SHA_C -> counted
            PrConversationComment {
                id: "c7".to_string(),
                author_login: "agent-peer".to_string(),
                author_association: AuthorAssociation::Collaborator,
                created_at: ts("2026-12-10T12:12:00Z"),
                body: format!(
                    "<!-- fabrica:attempt v=1 type=review_failure count=1 head={SHA_C} credits=0.5 -->"
                ),
            },
            // Review failure by untrusted user -> ignored
            PrConversationComment {
                id: "c8".to_string(),
                author_login: "outsider".to_string(),
                author_association: AuthorAssociation::None,
                created_at: ts("2026-12-10T12:13:00Z"),
                body: format!(
                    "<!-- fabrica:attempt v=1 type=review_failure count=2 head={SHA_C} -->"
                ),
            },
            // Feedback attempt before reset -> excluded from active count, credits still counted
            PrConversationComment {
                id: "c9".to_string(),
                author_login: "agent-author".to_string(),
                author_association: AuthorAssociation::Member,
                created_at: ts("2026-12-10T10:30:00Z"),
                body: format!(
                    "<!-- fabrica:attempt v=1 type=feedback count=1 head={SHA_A} credits=0.25 -->"
                ),
            },
            // Spoofed feedback marker by non-author -> ignored completely
            PrConversationComment {
                id: "c10".to_string(),
                author_login: "agent-peer".to_string(),
                author_association: AuthorAssociation::Member,
                created_at: ts("2026-12-10T12:14:00Z"),
                body: format!(
                    "<!-- fabrica:attempt v=1 type=feedback count=1 head={SHA_C} credits=99.0 -->"
                ),
            },
            // Feedback attempt after reset (duplicate markers in same comment counted once)
            PrConversationComment {
                id: "c11".to_string(),
                author_login: "agent-author".to_string(),
                author_association: AuthorAssociation::Member,
                created_at: ts("2026-12-10T12:15:00Z"),
                body: format!(
                    "<!-- fabrica:attempt v=1 type=feedback count=1 head={SHA_C} credits=0.75 -->\n\
                     <!-- fabrica:attempt v=1 type=feedback count=1 head={SHA_C} -->"
                ),
            },
        ];

        let timeline = vec![
            // Unauthorized self-unlabel by PR author -> ignored
            NeedsHumanUnlabelEvent {
                label: NEEDS_HUMAN_LABEL.to_string(),
                actor_login: "agent-author".to_string(),
                actor_has_write_permission: true,
                created_at: ts("2026-12-10T13:00:00Z"),
            },
            // Authorized human unlabel -> resets window at 11:00
            NeedsHumanUnlabelEvent {
                label: NEEDS_HUMAN_LABEL.to_string(),
                actor_login: "human-maintainer".to_string(),
                actor_has_write_permission: true,
                created_at: ts("2026-12-10T11:00:00Z"),
            },
        ];

        let counts = compute_pr_attempt_counts("agent-author", SHA_C, &comments, &timeline, &[]);
        assert_eq!(counts.reset_at, Some(ts("2026-12-10T11:00:00Z")));
        assert_eq!(counts.ci_fix_attempts, 1);
        assert_eq!(counts.sync_attempts, 1);
        assert_eq!(counts.review_failures, 1);
        assert_eq!(counts.feedback_attempts, 1);
        assert!((counts.cumulative_credits - 5.0).abs() < 1e-6);
    }

    #[test]
    fn trace_anchor_roundtrips() {
        let anchor = TraceAnchor {
            v: 1,
            issue: 42,
            trace_id: "4d8f2a1c9b7e3051a6c4e2d8f0193b7a".to_string(),
            claimed_at: ts("2026-12-10T18:05:12Z"),
        };
        let line = anchor.format_comment_line().unwrap();
        assert_eq!(
            line,
            "<!-- fabrica:trace v=1 issue=42 trace_id=4d8f2a1c9b7e3051a6c4e2d8f0193b7a claimed_at=2026-12-10T18:05:12Z -->"
        );
        assert_eq!(
            parse_trace_anchor(&format!("Closes #42\n\n{line}")),
            Some(anchor)
        );
    }

    #[test]
    fn trace_anchor_rejects_zero_issue_invalid_version_and_invalid_trace_id() {
        let valid_trace_id = "4d8f2a1c9b7e3051a6c4e2d8f0193b7a";
        let claimed_at = ts("2026-12-10T18:05:12Z");

        let zero_issue = TraceAnchor {
            v: 1,
            issue: 0,
            trace_id: valid_trace_id.to_string(),
            claimed_at,
        };
        assert_eq!(
            zero_issue.format_comment_line(),
            Err(MarkerError::InvalidIssue)
        );
        assert_eq!(
            parse_trace_anchor(&format!(
                "<!-- fabrica:trace v=1 issue=0 trace_id={valid_trace_id} claimed_at=2026-12-10T18:05:12Z -->"
            )),
            None
        );

        let bad_version = TraceAnchor {
            v: 2,
            issue: 42,
            trace_id: valid_trace_id.to_string(),
            claimed_at,
        };
        assert_eq!(
            bad_version.format_comment_line(),
            Err(MarkerError::InvalidVersion(2))
        );

        for bad_trace_id in [
            "",
            "00000000000000000000000000000000",
            "4D8F2A1C9B7E3051A6C4E2D8F0193B7A",
            "not-a-valid-trace-id",
        ] {
            let bad_trace = TraceAnchor {
                v: 1,
                issue: 42,
                trace_id: bad_trace_id.to_string(),
                claimed_at,
            };
            assert_eq!(
                bad_trace.format_comment_line(),
                Err(MarkerError::InvalidFieldValue {
                    field: "trace_id",
                    value: bad_trace_id.to_string(),
                })
            );
        }
    }

    #[test]
    fn attempt_marker_supports_bot_logins_and_rejects_double_hyphen() {
        let bot_marker = AttemptMarker {
            v: 1,
            attempt_type: AttemptType::Feedback,
            count: 1,
            head: SHA_A.to_string(),
            from: Some(SHA_B.to_string()),
            agent: Some("fabrica-alejandro[bot]".to_string()),
            at: Some(ts("2026-12-10T11:05:00Z")),
            credits: None,
        };
        let line = bot_marker.format_comment_line().unwrap();
        assert!(line.contains("agent=fabrica-alejandro[bot]"));
        assert_eq!(parse_attempt_markers(&line), vec![bot_marker]);

        let invalid = AttemptMarker {
            v: 1,
            attempt_type: AttemptType::Feedback,
            count: 1,
            head: SHA_A.to_string(),
            from: None,
            agent: Some("bad--agent".to_string()),
            at: None,
            credits: None,
        };
        assert!(matches!(
            invalid.format_comment_line(),
            Err(MarkerError::InvalidFieldValue { field: "agent", .. })
        ));
        assert_eq!(
            parse_attempt_markers(&format!(
                "<!-- fabrica:attempt v=1 type=feedback count=1 head={SHA_A} agent=bad--agent -->"
            )),
            Vec::<AttemptMarker>::new()
        );
    }

    #[test]
    fn latest_author_feedback_marker_at_filters_by_author_type_fences_and_reset_window() {
        let comments = vec![
            // Author feedback before reset -> excluded when reset_at is 11:00
            PrConversationComment {
                id: "c1".to_string(),
                author_login: "fabrica-alejandro[bot]".to_string(),
                author_association: AuthorAssociation::Contributor,
                created_at: ts("2026-12-10T10:30:00Z"),
                body: format!(
                    "<!-- fabrica:attempt v=1 type=feedback count=1 head={SHA_A} agent=fabrica-alejandro[bot] -->"
                ),
            },
            // Spoofed feedback by non-author after reset -> ignored
            PrConversationComment {
                id: "c2".to_string(),
                author_login: "human-reviewer".to_string(),
                author_association: AuthorAssociation::Owner,
                created_at: ts("2026-12-10T11:20:00Z"),
                body: format!("<!-- fabrica:attempt v=1 type=feedback count=1 head={SHA_B} -->"),
            },
            // Quoted feedback marker inside code fence by author -> ignored
            PrConversationComment {
                id: "c3".to_string(),
                author_login: "fabrica-alejandro[bot]".to_string(),
                author_association: AuthorAssociation::Contributor,
                created_at: ts("2026-12-10T11:25:00Z"),
                body: format!(
                    "```html\n<!-- fabrica:attempt v=1 type=feedback count=2 head={SHA_B} -->\n```"
                ),
            },
            // Author ci_fix and sync markers after reset -> ignored (not type=feedback)
            PrConversationComment {
                id: "c4".to_string(),
                author_login: "fabrica-alejandro[bot]".to_string(),
                author_association: AuthorAssociation::Contributor,
                created_at: ts("2026-12-10T11:30:00Z"),
                body: format!(
                    "<!-- fabrica:attempt v=1 type=ci_fix count=1 head={SHA_B} -->\n\
                     <!-- fabrica:attempt v=1 type=sync count=1 head={SHA_C} -->"
                ),
            },
            // Valid author feedback marker after reset (case-insensitive login match)
            PrConversationComment {
                id: "c5".to_string(),
                author_login: "Fabrica-Alejandro[bot]".to_string(),
                author_association: AuthorAssociation::Contributor,
                created_at: ts("2026-12-10T11:10:00Z"),
                body: format!(
                    "Addressed feedback.\n<!-- fabrica:attempt v=1 type=feedback count=2 head={SHA_B} agent=fabrica-alejandro[bot] -->"
                ),
            },
        ];

        assert_eq!(
            latest_author_feedback_marker_at(
                "fabrica-alejandro[bot]",
                &comments,
                Some(ts("2026-12-10T11:00:00Z")),
            ),
            Some(ts("2026-12-10T11:10:00Z"))
        );
        // Reset at exact timestamp of c5 excludes c5 (strict `>`).
        assert_eq!(
            latest_author_feedback_marker_at(
                "fabrica-alejandro[bot]",
                &comments,
                Some(ts("2026-12-10T11:10:00Z")),
            ),
            None
        );
        // Empty PR author fails closed.
        assert_eq!(
            latest_author_feedback_marker_at("  ", &comments, None),
            None
        );
    }
}
