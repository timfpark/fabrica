use crate::diagnostics::is_bot_login;
use crate::markdown::{MarkdownFence, detect_opening_fence};
use crate::marker::{
    ActorUserType, KnownMarkerKind, MarkerActor, MarkerFormatError, MarkerRejection,
    MarkerRejectionReason, MarkerSurface, MarkerVerificationContext, ParsedMarker,
    TrustedActorPolicy, VerifiedTraceAnchor, extract_markers, format_kv_marker, parse_positive_u32,
    verify_attempt_marker,
};
use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fmt;

pub const ATTEMPT_MARKER_VERSION: u32 = 1;
pub const TRACE_ANCHOR_VERSION: u32 = 1;
pub const NEEDS_HUMAN_LABEL: &str = "needs-human";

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

    #[error("formatted marker line length {len} exceeds {max}-byte ceiling")]
    LineTooLong { len: usize, max: usize },
}

impl AttemptMarker {
    /// Formats the canonical single-line HTML comment in ADR 0003 / ADR 0016 key order:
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

        let count_str = self.count.to_string();
        let at_str = self
            .at
            .as_ref()
            .map(|at| at.to_rfc3339_opts(SecondsFormat::Secs, true));
        let credits_str = self.credits.map(format_credits);

        let mut fields: Vec<(&str, &str)> = vec![
            ("type", self.attempt_type.as_str()),
            ("count", &count_str),
            ("head", &self.head),
        ];
        if let Some(from) = &self.from {
            fields.push(("from", from));
        }
        if let Some(agent) = &self.agent {
            fields.push(("agent", agent));
        }
        if let Some(at) = &at_str {
            fields.push(("at", at));
        }
        if let Some(credits) = &credits_str {
            fields.push(("credits", credits));
        }

        format_kv_marker("attempt", self.v, &fields).map_err(|err| match err {
            MarkerFormatError::LineTooLong { len, max } => MarkerError::LineTooLong { len, max },
            MarkerFormatError::InvalidVersion(v) => MarkerError::InvalidVersion(v),
            MarkerFormatError::InvalidValue { value, .. } => MarkerError::InvalidFieldValue {
                field: "agent",
                value,
            },
            other => MarkerError::InvalidFieldValue {
                field: "marker",
                value: other.to_string(),
            },
        })
    }
}

/// Lightweight PR body trace anchor defined in ADR 0003 Section 5 and canonically specified in
/// ADR 0016 Section 1.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraceAnchor {
    pub v: u32,
    pub issue: u64,
    pub trace_id: String,
    pub claimed_at: DateTime<Utc>,
}

impl From<VerifiedTraceAnchor> for TraceAnchor {
    fn from(verified: VerifiedTraceAnchor) -> Self {
        Self {
            v: verified.version,
            issue: verified.issue,
            trace_id: verified.trace_id,
            claimed_at: verified.claimed_at,
        }
    }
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
        let issue_str = self.issue.to_string();
        let claimed_at_str = self.claimed_at.to_rfc3339_opts(SecondsFormat::Secs, true);
        format_kv_marker(
            "trace",
            self.v,
            &[
                ("issue", &issue_str),
                ("trace_id", &self.trace_id),
                ("claimed_at", &claimed_at_str),
            ],
        )
        .map_err(|err| match err {
            MarkerFormatError::LineTooLong { len, max } => MarkerError::LineTooLong { len, max },
            MarkerFormatError::InvalidVersion(v) => MarkerError::InvalidVersion(v),
            other => MarkerError::InvalidFieldValue {
                field: "trace",
                value: other.to_string(),
            },
        })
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

/// Parses all valid `fabrica:attempt` markers from a PR conversation comment body via the
/// shared ADR 0016 `fabrica-core::marker` pipeline.
/// Unknown valid `snake_case` `type` values and unknown keys are ignored for forward compatibility.
pub fn parse_attempt_markers(body: &str) -> Vec<AttemptMarker> {
    let extracted = extract_markers(body, MarkerSurface::PrComment);
    let mut markers = Vec::new();

    for parsed in &extracted.markers {
        if parsed.known_kind != KnownMarkerKind::Attempt {
            continue;
        }
        if let Ok(Some(marker)) = attempt_marker_from_parsed(parsed) {
            markers.push(marker);
        }
    }

    markers
}

/// Parses the canonical `fabrica:trace` anchor from a PR body via the shared ADR 0016
/// `fabrica-core::marker` pipeline with `--`/alphabet validation and single-cardinality
/// enforcement (returning `None` when two or more conflicting `fabrica:trace` markers appear).
///
/// Callers with repository and trust-policy context should prefer
/// [`crate::marker::verify_trace_anchor`] to additionally enforce deterministic `trace_id`
/// cryptographic cross-checking, fork/trust verification, backlog-issue exclusion, and
/// closing-reference cross-checking.
pub fn parse_trace_anchor(body: &str) -> Option<TraceAnchor> {
    let extracted = extract_markers(body, MarkerSurface::PrBody);
    let mut candidates = Vec::new();

    for parsed in &extracted.markers {
        if parsed.known_kind != KnownMarkerKind::Trace {
            continue;
        }
        if let Some(anchor) = trace_anchor_from_parsed(parsed) {
            candidates.push(anchor);
        }
    }

    let first = candidates.first()?.clone();
    let has_conflict = candidates.iter().skip(1).any(|other| {
        other.issue != first.issue
            || other.trace_id != first.trace_id
            || other.claimed_at != first.claimed_at
    });
    if has_conflict {
        return None;
    }

    Some(first)
}

fn trace_anchor_from_parsed(parsed: &ParsedMarker) -> Option<TraceAnchor> {
    let v = parsed.version().unwrap_or(TRACE_ANCHOR_VERSION);
    if v != TRACE_ANCHOR_VERSION {
        return None;
    }
    let issue = parsed.field("issue")?.parse::<u64>().ok()?;
    if issue == 0 {
        return None;
    }
    let trace_id = parsed.field("trace_id")?;
    if !is_valid_trace_id(trace_id) {
        return None;
    }
    let claimed_at = parse_utc_rfc3339(parsed.field("claimed_at")?)?;
    Some(TraceAnchor {
        v,
        issue,
        trace_id: trace_id.to_string(),
        claimed_at,
    })
}

fn parse_utc_rfc3339(raw: &str) -> Option<DateTime<Utc>> {
    let parsed = DateTime::parse_from_rfc3339(raw).ok()?;
    (parsed.offset().local_minus_utc() == 0).then(|| parsed.with_timezone(&Utc))
}

fn is_valid_snake_slug(s: &str) -> bool {
    let bytes = s.as_bytes();
    !bytes.is_empty()
        && bytes[0].is_ascii_lowercase()
        && bytes[1..]
            .iter()
            .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

fn make_attempt_rejection(
    parsed: &ParsedMarker,
    reason_code: MarkerRejectionReason,
    details: impl Into<String>,
) -> MarkerRejection {
    MarkerRejection {
        marker_kind: parsed.kind.clone(),
        trust_tier: parsed.trust_tier,
        surface: parsed.surface,
        reason_code,
        details: details.into(),
        span: parsed.span,
    }
}

fn attempt_marker_from_parsed(
    parsed: &ParsedMarker,
) -> Result<Option<AttemptMarker>, MarkerRejection> {
    let v = parsed.version().unwrap_or(ATTEMPT_MARKER_VERSION);
    if v != ATTEMPT_MARKER_VERSION {
        return Err(make_attempt_rejection(
            parsed,
            MarkerRejectionReason::UnsupportedVersion,
            format!("unsupported fabrica:attempt version {v}"),
        ));
    }

    let raw_type = parsed.field("type").ok_or_else(|| {
        make_attempt_rejection(
            parsed,
            MarkerRejectionReason::MissingRequiredField,
            "fabrica:attempt missing required 'type' field",
        )
    })?;
    if !is_valid_snake_slug(raw_type) {
        return Err(make_attempt_rejection(
            parsed,
            MarkerRejectionReason::MissingRequiredField,
            "fabrica:attempt 'type' must be a valid snake_case identifier",
        ));
    }

    let raw_count = parsed.field("count").ok_or_else(|| {
        make_attempt_rejection(
            parsed,
            MarkerRejectionReason::MissingRequiredField,
            "fabrica:attempt missing required 'count' field",
        )
    })?;
    let count = parse_positive_u32(raw_count).ok_or_else(|| {
        make_attempt_rejection(
            parsed,
            MarkerRejectionReason::MissingRequiredField,
            "fabrica:attempt 'count' must be a positive 32-bit integer >= 1",
        )
    })?;

    let head = parsed.field("head").ok_or_else(|| {
        make_attempt_rejection(
            parsed,
            MarkerRejectionReason::MissingRequiredField,
            "fabrica:attempt missing required 'head' field",
        )
    })?;
    if !is_valid_sha40(head) {
        return Err(make_attempt_rejection(
            parsed,
            MarkerRejectionReason::MissingRequiredField,
            "fabrica:attempt 'head' must be 40 lowercase hex characters",
        ));
    }

    let from = match parsed.field("from") {
        Some(raw) => {
            if !is_valid_sha40(raw) {
                return Err(make_attempt_rejection(
                    parsed,
                    MarkerRejectionReason::MissingRequiredField,
                    "fabrica:attempt 'from' must be 40 lowercase hex characters",
                ));
            }
            Some(raw.to_string())
        }
        None => None,
    };

    let agent = parsed.field("agent").map(str::to_string);

    let at = match parsed.field("at") {
        Some(raw) => Some(parse_utc_rfc3339(raw).ok_or_else(|| {
            make_attempt_rejection(
                parsed,
                MarkerRejectionReason::MissingRequiredField,
                "fabrica:attempt 'at' must be a valid UTC RFC 3339 timestamp",
            )
        })?),
        None => None,
    };

    let credits = match parsed.field("credits") {
        Some(raw) => {
            let val = raw
                .parse::<f64>()
                .ok()
                .filter(|v| v.is_finite() && *v >= 0.0)
                .ok_or_else(|| {
                    make_attempt_rejection(
                        parsed,
                        MarkerRejectionReason::MissingRequiredField,
                        "fabrica:attempt 'credits' must be a finite non-negative number",
                    )
                })?;
            Some(val)
        }
        None => None,
    };

    // ADR 0016 Section 1 forward compatibility: ignore unrecognized extensible `type=` slugs.
    let Some(attempt_type) = AttemptType::parse(raw_type) else {
        return Ok(None);
    };

    Ok(Some(AttemptMarker {
        v,
        attempt_type,
        count,
        head: head.to_string(),
        from,
        agent,
        at,
        credits,
    }))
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

/// Top-level PR conversation comment input for ADR 0003 / ADR 0016 marker evaluation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrConversationComment {
    pub id: String,
    pub author_login: String,
    pub author_user_type: Option<ActorUserType>,
    pub author_association: AuthorAssociation,
    pub created_at: DateTime<Utc>,
    pub body: String,
}

impl PrConversationComment {
    /// Converts this comment's author metadata into an ADR 0016 [`MarkerActor`].
    #[must_use]
    pub fn to_marker_actor(&self) -> MarkerActor {
        let mut actor =
            MarkerActor::new(&self.author_login).with_author_association(self.author_association);
        if let Some(user_type) = self.author_user_type {
            actor = actor.with_user_type(user_type);
        }
        actor
    }
}

/// Structured ADR 0016 marker rejection associated with a PR conversation comment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommentMarkerRejection {
    pub comment_id: String,
    pub actor_login: String,
    pub rejection: MarkerRejection,
}

/// Result of computing PR attempt counts alongside fail-closed ADR 0016 marker rejections.
#[derive(Debug, Clone, PartialEq)]
pub struct PrAttemptCountsEvaluation {
    pub counts: PrAttemptCounts,
    pub rejections: Vec<CommentMarkerRejection>,
    /// Comment IDs containing an ADR 0016 verified PR-author `type=feedback` marker
    /// within the active `needs-human` reset window.
    pub verified_feedback_comment_ids: BTreeSet<String>,
    /// Comment IDs containing an ADR 0016 verified PR-author `type=feedback` marker
    /// across the full PR lifetime (independent of `needs-human` resets).
    pub lifetime_verified_feedback_comment_ids: BTreeSet<String>,
}

/// Timeline `unlabeled` event for `needs-human` retry-window reset detection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NeedsHumanUnlabelEvent {
    pub label: String,
    pub actor_login: String,
    pub actor_has_write_permission: bool,
    pub created_at: DateTime<Utc>,
}

impl NeedsHumanUnlabelEvent {
    pub fn is_authorized_reset(&self, pr_author: &str, policy: &TrustedActorPolicy) -> bool {
        self.label == NEEDS_HUMAN_LABEL
            && !self.actor_login.trim().is_empty()
            && !self.actor_login.eq_ignore_ascii_case(pr_author)
            && self.actor_has_write_permission
            && !is_bot_login(&self.actor_login)
            && !policy.is_in_trusted_pool(&self.actor_login)
    }
}

/// Effective deduplicated attempt counts for a PR after applying ADR 0016 trust verification,
/// author/peer role filtering, `needs-human` reset windowing, and SHA/comment deduplication.
#[derive(Debug, Clone, PartialEq)]
pub struct PrAttemptCounts {
    pub ci_fix_attempts: u32,
    pub sync_attempts: u32,
    pub review_failures: u32,
    pub feedback_attempts: u32,
    pub reset_at: Option<DateTime<Utc>>,
    /// Diagnostic only: the trusted reset corroborated by verified attempts on this head.
    pub current_head_reset_at: Option<DateTime<Utc>>,
    pub cumulative_credits: f64,
}

/// Computes `ci_fix_attempts`, `sync_attempts`, `review_failures`, `feedback_attempts`, and
/// cumulative `credits` across top-level PR comments according to ADR 0003 Section 4 and
/// ADR 0016 Section 3, returning both the effective counts and any fail-closed marker rejections.
pub fn evaluate_pr_attempt_counts(
    pr_author: &str,
    current_head_sha: &str,
    comments: &[PrConversationComment],
    timeline_events: &[NeedsHumanUnlabelEvent],
    bot_exclusions: &[String],
    policy: &TrustedActorPolicy,
) -> PrAttemptCountsEvaluation {
    let reset_at = timeline_events
        .iter()
        .filter(|ev| ev.is_authorized_reset(pr_author, policy))
        .filter(|ev| {
            !bot_exclusions
                .iter()
                .any(|bot| bot.eq_ignore_ascii_case(&ev.actor_login))
        })
        .map(|ev| ev.created_at)
        .max();

    let mut ordered: Vec<&PrConversationComment> = comments.iter().collect();
    ordered.sort_by(|a, b| {
        a.created_at
            .cmp(&b.created_at)
            .then_with(|| a.id.cmp(&b.id))
    });

    let mut ci_fix_heads: BTreeSet<String> = BTreeSet::new();
    let mut sync_heads: BTreeSet<String> = BTreeSet::new();
    let mut review_failure_comment_ids: BTreeSet<String> = BTreeSet::new();
    let mut feedback_comment_ids: BTreeSet<String> = BTreeSet::new();
    let mut lifetime_verified_feedback_comment_ids: BTreeSet<String> = BTreeSet::new();
    let mut cumulative_credits = 0.0_f64;
    let mut rejections = Vec::new();
    let mut latest_match = None;
    let mut latest_conflict = None;
    let mut observe_head = |marker: &AttemptMarker, created_at| {
        if marker.head.eq_ignore_ascii_case(current_head_sha) {
            if reset_at.is_some_and(|reset| created_at <= reset) {
                latest_match = Some(created_at);
            }
        } else {
            latest_conflict = Some(created_at);
        }
    };

    for comment in ordered {
        let actor = comment.to_marker_actor();
        let extracted = extract_markers(&comment.body, MarkerSurface::PrComment);

        for rejection in extracted.rejections {
            rejections.push(CommentMarkerRejection {
                comment_id: comment.id.clone(),
                actor_login: comment.author_login.clone(),
                rejection,
            });
        }

        let mut active_ctx =
            MarkerVerificationContext::for_pr_comment(&actor, pr_author, current_head_sha)
                .with_comment_created_at(comment.created_at);
        if let Some(reset) = reset_at {
            active_ctx = active_ctx.with_needs_human_reset_at(reset);
        }

        for parsed in &extracted.markers {
            if parsed.known_kind != KnownMarkerKind::Attempt {
                continue;
            }

            match verify_attempt_marker(parsed, &active_ctx, policy) {
                Ok(true) => match attempt_marker_from_parsed(parsed) {
                    Ok(Some(marker)) => {
                        observe_head(&marker, comment.created_at);
                        if let Some(c) = marker.credits {
                            cumulative_credits += c;
                        }
                        match marker.attempt_type {
                            AttemptType::CiFix => {
                                ci_fix_heads.insert(marker.head);
                            }
                            AttemptType::Sync => {
                                sync_heads.insert(marker.head);
                            }
                            AttemptType::ReviewFailure => {
                                review_failure_comment_ids.insert(comment.id.clone());
                            }
                            AttemptType::Feedback => {
                                feedback_comment_ids.insert(comment.id.clone());
                                lifetime_verified_feedback_comment_ids.insert(comment.id.clone());
                            }
                        }
                    }
                    Ok(None) => {
                        // Forward-compatible unrecognized snake_case `type` slug.
                    }
                    Err(conv_rejection) => {
                        rejections.push(CommentMarkerRejection {
                            comment_id: comment.id.clone(),
                            actor_login: comment.author_login.clone(),
                            rejection: conv_rejection,
                        });
                    }
                },
                Ok(false) => {
                    // Forward-compatible unrecognized snake_case `type` slug.
                }
                Err(rejection) => {
                    // Cumulative per-issue credits (and Stage 4 feedback summaries) span the full
                    // PR lifetime across `needs-human` resets and prior-head `review_failure`
                    // comments, provided trust, syntax, and role/author checks still succeed.
                    if rejection.reason_code == MarkerRejectionReason::ScopeMismatch
                        && let Some(marker_head) = parsed.field("head")
                    {
                        let lifetime_ctx = MarkerVerificationContext::for_pr_comment(
                            &actor,
                            pr_author,
                            marker_head,
                        )
                        .with_comment_created_at(comment.created_at);
                        if matches!(
                            verify_attempt_marker(parsed, &lifetime_ctx, policy),
                            Ok(true)
                        ) {
                            match attempt_marker_from_parsed(parsed) {
                                Ok(Some(marker)) => {
                                    observe_head(&marker, comment.created_at);
                                    if let Some(c) = marker.credits {
                                        cumulative_credits += c;
                                    }
                                    if marker.attempt_type == AttemptType::Feedback {
                                        lifetime_verified_feedback_comment_ids
                                            .insert(comment.id.clone());
                                    }
                                }
                                Ok(None) => {}
                                Err(conv_rejection) => {
                                    rejections.push(CommentMarkerRejection {
                                        comment_id: comment.id.clone(),
                                        actor_login: comment.author_login.clone(),
                                        rejection: conv_rejection,
                                    });
                                }
                            }
                        }
                    }
                    rejections.push(CommentMarkerRejection {
                        comment_id: comment.id.clone(),
                        actor_login: comment.author_login.clone(),
                        rejection,
                    });
                }
            }
        }
    }

    PrAttemptCountsEvaluation {
        counts: PrAttemptCounts {
            ci_fix_attempts: u32::try_from(ci_fix_heads.len()).unwrap_or(u32::MAX),
            sync_attempts: u32::try_from(sync_heads.len()).unwrap_or(u32::MAX),
            review_failures: u32::try_from(review_failure_comment_ids.len()).unwrap_or(u32::MAX),
            feedback_attempts: u32::try_from(feedback_comment_ids.len()).unwrap_or(u32::MAX),
            reset_at,
            // A tie is ambiguous, regardless of comment-ID ordering.
            current_head_reset_at: reset_at.filter(|_| latest_match > latest_conflict),
            cumulative_credits,
        },
        rejections,
        verified_feedback_comment_ids: feedback_comment_ids,
        lifetime_verified_feedback_comment_ids,
    }
}

/// Convenience wrapper around [`evaluate_pr_attempt_counts`] returning only the effective counts.
pub fn compute_pr_attempt_counts(
    pr_author: &str,
    current_head_sha: &str,
    comments: &[PrConversationComment],
    timeline_events: &[NeedsHumanUnlabelEvent],
    bot_exclusions: &[String],
    policy: &TrustedActorPolicy,
) -> PrAttemptCounts {
    evaluate_pr_attempt_counts(
        pr_author,
        current_head_sha,
        comments,
        timeline_events,
        bot_exclusions,
        policy,
    )
    .counts
}

/// Returns `true` when `comment` contains at least one ADR 0016 verified PR-author
/// `type=feedback` `AttemptMarker` under `policy` (and strictly after `reset_at` when provided).
pub fn comment_has_verified_author_feedback_marker(
    pr_author: &str,
    comment: &PrConversationComment,
    reset_at: Option<DateTime<Utc>>,
    policy: &TrustedActorPolicy,
) -> bool {
    let actor = comment.to_marker_actor();
    let mut ctx = MarkerVerificationContext::new(&actor)
        .with_pr_author(pr_author)
        .with_comment_created_at(comment.created_at);
    if let Some(reset) = reset_at {
        ctx = ctx.with_needs_human_reset_at(reset);
    }

    let extracted = extract_markers(&comment.body, MarkerSurface::PrComment);
    extracted.markers.iter().any(|parsed| {
        parsed.known_kind == KnownMarkerKind::Attempt
            && parsed.field("type") == Some(AttemptType::Feedback.as_str())
            && matches!(verify_attempt_marker(parsed, &ctx, policy), Ok(true))
            && matches!(
                attempt_marker_from_parsed(parsed),
                Ok(Some(marker)) if marker.attempt_type == AttemptType::Feedback
            )
    })
}

/// Returns the latest server-authored GitHub comment `created_at` timestamp among comments
/// posted by a trusted `pr_author` containing an ADR 0016 verified `type=feedback`
/// `AttemptMarker` within the active `needs-human` reset window
/// (`reset_at.is_none_or(|reset| comment.created_at > reset)`).
pub fn latest_author_feedback_marker_at(
    pr_author: &str,
    comments: &[PrConversationComment],
    reset_at: Option<DateTime<Utc>>,
    policy: &TrustedActorPolicy,
) -> Option<DateTime<Utc>> {
    comments
        .iter()
        .filter(|comment| {
            comment_has_verified_author_feedback_marker(pr_author, comment, reset_at, policy)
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
    crate::marker::is_valid_marker_value(s)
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

    fn make_comment(
        id: &str,
        author_login: &str,
        author_user_type: Option<ActorUserType>,
        author_association: AuthorAssociation,
        created_at: &str,
        body: String,
    ) -> PrConversationComment {
        PrConversationComment {
            id: id.to_string(),
            author_login: author_login.to_string(),
            author_user_type,
            author_association,
            created_at: ts(created_at),
            body,
        }
    }

    #[test]
    fn author_filter_sha_dedup_and_needs_human_reset_work_per_adr_0003() {
        let comments = vec![
            // Before reset: should be excluded from retry counts after human removes needs-human,
            // but credits still accumulate across the issue lifetime.
            make_comment(
                "c1",
                "agent-author",
                Some(ActorUserType::User),
                AuthorAssociation::Member,
                "2026-12-10T10:00:00Z",
                format!(
                    "<!-- fabrica:attempt v=1 type=ci_fix count=1 head={SHA_A} credits=2.5 -->"
                ),
            ),
            // Spoofed ci_fix by non-author: ignored completely
            make_comment(
                "c2",
                "random-user",
                Some(ActorUserType::User),
                AuthorAssociation::None,
                "2026-12-10T12:00:00Z",
                format!(
                    "<!-- fabrica:attempt v=1 type=ci_fix count=1 head={SHA_B} credits=99.0 -->"
                ),
            ),
            // Duplicate ci_fix for same SHA_B after reset: counted once
            make_comment(
                "c3",
                "agent-author",
                Some(ActorUserType::User),
                AuthorAssociation::Member,
                "2026-12-10T12:05:00Z",
                format!(
                    "<!-- fabrica:attempt v=1 type=ci_fix count=1 head={SHA_B} credits=1.0 -->"
                ),
            ),
            make_comment(
                "c4",
                "agent-author",
                Some(ActorUserType::User),
                AuthorAssociation::Member,
                "2026-12-10T12:06:00Z",
                format!("<!-- fabrica:attempt v=1 type=ci_fix count=2 head={SHA_B} -->"),
            ),
            // Sync attempt after reset
            make_comment(
                "c5",
                "agent-author",
                Some(ActorUserType::User),
                AuthorAssociation::Member,
                "2026-12-10T12:10:00Z",
                format!("<!-- fabrica:attempt v=1 type=sync count=1 head={SHA_C} -->"),
            ),
            // Review failure by peer on old head SHA_A -> ignored for current head SHA_C
            make_comment(
                "c6",
                "agent-peer",
                Some(ActorUserType::User),
                AuthorAssociation::Collaborator,
                "2026-12-10T12:11:00Z",
                format!("<!-- fabrica:attempt v=1 type=review_failure count=1 head={SHA_A} -->"),
            ),
            // Review failure by trusted peer on current head SHA_C -> counted
            make_comment(
                "c7",
                "agent-peer",
                Some(ActorUserType::User),
                AuthorAssociation::Collaborator,
                "2026-12-10T12:12:00Z",
                format!(
                    "<!-- fabrica:attempt v=1 type=review_failure count=1 head={SHA_C} credits=0.5 -->"
                ),
            ),
            // Review failure by untrusted user -> ignored
            make_comment(
                "c8",
                "outsider",
                Some(ActorUserType::User),
                AuthorAssociation::None,
                "2026-12-10T12:13:00Z",
                format!("<!-- fabrica:attempt v=1 type=review_failure count=2 head={SHA_C} -->"),
            ),
            // Feedback attempt before reset -> excluded from active count, credits still counted
            make_comment(
                "c9",
                "agent-author",
                Some(ActorUserType::User),
                AuthorAssociation::Member,
                "2026-12-10T10:30:00Z",
                format!(
                    "<!-- fabrica:attempt v=1 type=feedback count=1 head={SHA_A} credits=0.25 -->"
                ),
            ),
            // Spoofed feedback marker by non-author -> ignored completely
            make_comment(
                "c10",
                "agent-peer",
                Some(ActorUserType::User),
                AuthorAssociation::Member,
                "2026-12-10T12:14:00Z",
                format!(
                    "<!-- fabrica:attempt v=1 type=feedback count=1 head={SHA_C} credits=99.0 -->"
                ),
            ),
            // Feedback attempt after reset (duplicate markers in same comment counted once)
            make_comment(
                "c11",
                "agent-author",
                Some(ActorUserType::User),
                AuthorAssociation::Member,
                "2026-12-10T12:15:00Z",
                format!(
                    "<!-- fabrica:attempt v=1 type=feedback count=1 head={SHA_C} credits=0.75 -->\n\
                     <!-- fabrica:attempt v=1 type=feedback count=1 head={SHA_C} -->"
                ),
            ),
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

        let policy = TrustedActorPolicy::new("agent-author", ["agent-peer"]);
        let eval =
            evaluate_pr_attempt_counts("agent-author", SHA_C, &comments, &timeline, &[], &policy);
        let counts = eval.counts;
        assert_eq!(counts.reset_at, Some(ts("2026-12-10T11:00:00Z")));
        assert_eq!(counts.ci_fix_attempts, 1);
        assert_eq!(counts.sync_attempts, 1);
        assert_eq!(counts.review_failures, 1);
        assert_eq!(counts.feedback_attempts, 1);
        assert!((counts.cumulative_credits - 5.0).abs() < 1e-6);

        let rejected: Vec<(&str, MarkerRejectionReason)> = eval
            .rejections
            .iter()
            .map(|r| (r.comment_id.as_str(), r.rejection.reason_code))
            .collect();
        assert_eq!(
            rejected,
            vec![
                ("c1", MarkerRejectionReason::ScopeMismatch),
                ("c9", MarkerRejectionReason::ScopeMismatch),
                ("c2", MarkerRejectionReason::UntrustedAuthor),
                ("c6", MarkerRejectionReason::ScopeMismatch),
                ("c8", MarkerRejectionReason::UntrustedAuthor),
                ("c10", MarkerRejectionReason::UntrustedAuthor),
            ]
        );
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
            make_comment(
                "c1",
                "fabrica-alejandro[bot]",
                Some(ActorUserType::Bot),
                AuthorAssociation::Contributor,
                "2026-12-10T10:30:00Z",
                format!(
                    "<!-- fabrica:attempt v=1 type=feedback count=1 head={SHA_A} agent=fabrica-alejandro[bot] -->"
                ),
            ),
            // Spoofed feedback by non-author after reset -> ignored
            make_comment(
                "c2",
                "human-reviewer",
                Some(ActorUserType::User),
                AuthorAssociation::Owner,
                "2026-12-10T11:20:00Z",
                format!("<!-- fabrica:attempt v=1 type=feedback count=1 head={SHA_B} -->"),
            ),
            // Quoted feedback marker inside code fence by author -> ignored
            make_comment(
                "c3",
                "fabrica-alejandro[bot]",
                Some(ActorUserType::Bot),
                AuthorAssociation::Contributor,
                "2026-12-10T11:25:00Z",
                format!(
                    "```html\n<!-- fabrica:attempt v=1 type=feedback count=2 head={SHA_B} -->\n```"
                ),
            ),
            // Author ci_fix and sync markers after reset -> ignored (not type=feedback)
            make_comment(
                "c4",
                "fabrica-alejandro[bot]",
                Some(ActorUserType::Bot),
                AuthorAssociation::Contributor,
                "2026-12-10T11:30:00Z",
                format!(
                    "<!-- fabrica:attempt v=1 type=ci_fix count=1 head={SHA_B} -->\n\
                     <!-- fabrica:attempt v=1 type=sync count=1 head={SHA_C} -->"
                ),
            ),
            // Valid author feedback marker after reset (case-insensitive login match)
            make_comment(
                "c5",
                "Fabrica-Alejandro[bot]",
                Some(ActorUserType::Bot),
                AuthorAssociation::Contributor,
                "2026-12-10T11:10:00Z",
                format!(
                    "Addressed feedback.\n<!-- fabrica:attempt v=1 type=feedback count=2 head={SHA_B} agent=fabrica-alejandro[bot] -->"
                ),
            ),
        ];

        let policy = TrustedActorPolicy::new("fabrica-alejandro[bot]", Vec::<String>::new());
        let untrusted_policy =
            TrustedActorPolicy::new("fabrica-beatriz[bot]", Vec::<String>::new());

        assert_eq!(
            latest_author_feedback_marker_at(
                "fabrica-alejandro[bot]",
                &comments,
                Some(ts("2026-12-10T11:00:00Z")),
                &policy,
            ),
            Some(ts("2026-12-10T11:10:00Z"))
        );
        // Untrusted PR author (not in policy) fails closed even when comment.author == pr.author.
        assert_eq!(
            latest_author_feedback_marker_at(
                "fabrica-alejandro[bot]",
                &comments,
                Some(ts("2026-12-10T11:00:00Z")),
                &untrusted_policy,
            ),
            None
        );
        // Reset at exact timestamp of c5 excludes c5 (strict `>`).
        assert_eq!(
            latest_author_feedback_marker_at(
                "fabrica-alejandro[bot]",
                &comments,
                Some(ts("2026-12-10T11:10:00Z")),
                &policy,
            ),
            None
        );
        // Empty PR author fails closed.
        assert_eq!(
            latest_author_feedback_marker_at("  ", &comments, None, &policy),
            None
        );
    }

    #[test]
    fn evaluate_pr_attempt_counts_honors_trusted_bot_peer_review_failure_and_rejects_untrusted() {
        let comments = vec![
            // Trusted `[bot]` pool peer with `author_association: CONTRIBUTOR` (GitHub App reality)
            make_comment(
                "c-bot-trusted",
                "octo-agent-beatriz[bot]",
                Some(ActorUserType::Bot),
                AuthorAssociation::Contributor,
                "2026-12-10T12:00:00Z",
                format!(
                    "<!-- fabrica:attempt v=1 type=review_failure count=1 head={SHA_A} agent=octo-agent-beatriz[bot] credits=0.4 -->"
                ),
            ),
            // Unlisted `[bot]` even with Collaborator association -> rejected fail-closed
            make_comment(
                "c-bot-untrusted",
                "rogue-bot[bot]",
                Some(ActorUserType::Bot),
                AuthorAssociation::Collaborator,
                "2026-12-10T12:01:00Z",
                format!(
                    "<!-- fabrica:attempt v=1 type=review_failure count=2 head={SHA_A} agent=rogue-bot[bot] credits=50.0 -->"
                ),
            ),
            // Explicit non-bot `User` with live collaborator write permission -> counted
            make_comment(
                "c-user-write",
                "gh-token-peer",
                Some(ActorUserType::User),
                AuthorAssociation::Member,
                "2026-12-10T12:02:00Z",
                format!(
                    "<!-- fabrica:attempt v=1 type=review_failure count=3 head={SHA_A} credits=0.6 -->"
                ),
            ),
            // PR author posting `review_failure` -> rejected fail-closed
            make_comment(
                "c-self-rf",
                "octo-agent-alejandro[bot]",
                Some(ActorUserType::Bot),
                AuthorAssociation::Contributor,
                "2026-12-10T12:03:00Z",
                format!("<!-- fabrica:attempt v=1 type=review_failure count=4 head={SHA_A} -->"),
            ),
            // Blockquote, indented code, and multi-line HTML comment -> ignored cleanly
            make_comment(
                "c-non-exec",
                "octo-agent-beatriz[bot]",
                Some(ActorUserType::Bot),
                AuthorAssociation::Contributor,
                "2026-12-10T12:04:00Z",
                format!(
                    "> <!-- fabrica:attempt v=1 type=review_failure count=5 head={SHA_A} -->\n\
                     {indent}<!-- fabrica:attempt v=1 type=review_failure count=6 head={SHA_A} -->\n\
                     <!-- multiline\n\
                     <!-- fabrica:attempt v=1 type=review_failure count=7 head={SHA_A} -->\n\
                     -->",
                    indent = "    "
                ),
            ),
            // Duplicate key + wrong surface -> both emit structured rejections
            make_comment(
                "c-bad-syntax",
                "octo-agent-beatriz[bot]",
                Some(ActorUserType::Bot),
                AuthorAssociation::Contributor,
                "2026-12-10T12:05:00Z",
                format!(
                    "<!-- fabrica:attempt v=1 type=review_failure type=ci_fix count=1 head={SHA_A} -->\n\
                     <!-- fabrica:trace v=1 issue=42 trace_id=4d8f2a1c9b7e3051a6c4e2d8f0193b7a claimed_at=2026-12-10T18:05:12Z -->"
                ),
            ),
        ];

        let policy =
            TrustedActorPolicy::new("octo-agent-alejandro[bot]", ["octo-agent-beatriz[bot]"])
                .with_write_authorized_logins(["gh-token-peer"]);

        let eval = evaluate_pr_attempt_counts(
            "octo-agent-alejandro[bot]",
            SHA_A,
            &comments,
            &[],
            &[],
            &policy,
        );

        assert_eq!(eval.counts.review_failures, 2);
        assert!((eval.counts.cumulative_credits - 1.0).abs() < 1e-6);

        let reasons: Vec<(&str, &str, MarkerRejectionReason)> = eval
            .rejections
            .iter()
            .map(|r| {
                (
                    r.comment_id.as_str(),
                    r.rejection.marker_kind.as_str(),
                    r.rejection.reason_code,
                )
            })
            .collect();
        assert_eq!(
            reasons,
            vec![
                (
                    "c-bot-untrusted",
                    "attempt",
                    MarkerRejectionReason::UntrustedAuthor
                ),
                (
                    "c-self-rf",
                    "attempt",
                    MarkerRejectionReason::UntrustedAuthor
                ),
                (
                    "c-bad-syntax",
                    "attempt",
                    MarkerRejectionReason::DuplicateKey
                ),
                (
                    "c-bad-syntax",
                    "trace",
                    MarkerRejectionReason::InvalidSurface
                ),
            ]
        );
    }

    #[test]
    fn parse_trace_anchor_enforces_adr0016_stripping_alphabet_and_single_cardinality() {
        let valid_trace_1 = "4d8f2a1c9b7e3051a6c4e2d8f0193b7a";
        let valid_trace_2 = "11111111111111111111111111111111";

        // Blockquotes, indented code, and multi-line HTML comments are stripped.
        let quoted_only = format!(
            "> <!-- fabrica:trace v=1 issue=42 trace_id={valid_trace_1} claimed_at=2026-12-10T18:05:12Z -->\n\
             {indent}<!-- fabrica:trace v=1 issue=42 trace_id={valid_trace_1} claimed_at=2026-12-10T18:05:12Z -->\n\
             <!-- open\n\
             <!-- fabrica:trace v=1 issue=42 trace_id={valid_trace_1} claimed_at=2026-12-10T18:05:12Z -->\n\
             -->",
            indent = "    "
        );
        assert_eq!(parse_trace_anchor(&quoted_only), None);

        // Duplicate keys and `--` in values are rejected fail-closed.
        assert_eq!(
            parse_trace_anchor(&format!(
                "<!-- fabrica:trace v=1 issue=42 issue=42 trace_id={valid_trace_1} claimed_at=2026-12-10T18:05:12Z -->"
            )),
            None
        );
        assert_eq!(
            parse_trace_anchor(&format!(
                "<!-- fabrica:trace v=1 issue=42 trace_id={valid_trace_1} claimed_at=2026-12-10T18:05:12Z extra=bad--val -->"
            )),
            None
        );

        // Conflicting duplicate `fabrica:trace` markers fail closed (single cardinality).
        let conflicting = format!(
            "<!-- fabrica:trace v=1 issue=42 trace_id={valid_trace_1} claimed_at=2026-12-10T18:05:12Z -->\n\
             <!-- fabrica:trace v=1 issue=43 trace_id={valid_trace_2} claimed_at=2026-12-10T18:05:12Z -->"
        );
        assert_eq!(parse_trace_anchor(&conflicting), None);

        // Identical duplicate `fabrica:trace` markers remain unambiguous.
        let identical = format!(
            "<!-- fabrica:trace v=1 issue=42 trace_id={valid_trace_1} claimed_at=2026-12-10T18:05:12Z -->\n\
             <!-- fabrica:trace v=1 issue=42 trace_id={valid_trace_1} claimed_at=2026-12-10T18:05:12Z -->"
        );
        assert_eq!(parse_trace_anchor(&identical).map(|a| a.issue), Some(42));
    }

    #[test]
    fn evaluate_pr_attempt_counts_emits_scope_mismatch_for_stale_head_and_missing_pr_author_preserving_credits()
     {
        let comments = vec![
            make_comment(
                "c-stale-rf",
                "octo-agent-beatriz[bot]",
                Some(ActorUserType::Bot),
                AuthorAssociation::Contributor,
                "2026-12-10T12:00:00Z",
                format!(
                    "<!-- fabrica:attempt v=1 type=review_failure count=1 head={SHA_A} agent=octo-agent-beatriz[bot] credits=0.75 -->"
                ),
            ),
            make_comment(
                "c-current-rf",
                "octo-agent-beatriz[bot]",
                Some(ActorUserType::Bot),
                AuthorAssociation::Contributor,
                "2026-12-10T12:05:00Z",
                format!(
                    "<!-- fabrica:attempt v=1 type=review_failure count=1 head={SHA_B} agent=octo-agent-beatriz[bot] credits=0.25 -->"
                ),
            ),
        ];

        let policy =
            TrustedActorPolicy::new("octo-agent-alejandro[bot]", ["octo-agent-beatriz[bot]"]);

        // Stale-head `review_failure` produces `ScopeMismatch`, does not increment active
        // `review_failures`, and preserves lifetime `credits` (0.75 + 0.25 = 1.0).
        let eval = evaluate_pr_attempt_counts(
            "octo-agent-alejandro[bot]",
            SHA_B,
            &comments,
            &[],
            &[],
            &policy,
        );
        assert_eq!(eval.counts.review_failures, 1);
        assert!((eval.counts.cumulative_credits - 1.0).abs() < 1e-6);
        assert_eq!(eval.rejections.len(), 1);
        assert_eq!(eval.rejections[0].comment_id, "c-stale-rf");
        assert_eq!(
            eval.rejections[0].rejection.reason_code,
            MarkerRejectionReason::ScopeMismatch
        );

        // Missing/empty PR author fails closed with `ScopeMismatch` and accumulates zero
        // counts and zero credits even for trusted peer `review_failure` comments.
        let missing_author_eval =
            evaluate_pr_attempt_counts("   ", SHA_B, &comments, &[], &[], &policy);
        assert_eq!(missing_author_eval.counts.review_failures, 0);
        assert!((missing_author_eval.counts.cumulative_credits - 0.0).abs() < 1e-6);
        assert_eq!(missing_author_eval.rejections.len(), 2);
        assert!(
            missing_author_eval
                .rejections
                .iter()
                .all(|r| r.rejection.reason_code == MarkerRejectionReason::ScopeMismatch)
        );
    }

    #[test]
    fn attempt_marker_count_u32_boundary_is_consistent_across_counting_and_feedback_eligibility() {
        let policy = TrustedActorPolicy::new("octo-agent-alejandro[bot]", Vec::<String>::new());
        let max_u32 = u32::MAX;
        let overflow_u32 = u64::from(u32::MAX) + 1;

        let comment_valid_max = make_comment(
            "c-count-max",
            "octo-agent-alejandro[bot]",
            Some(ActorUserType::Bot),
            AuthorAssociation::Contributor,
            "2026-12-10T12:00:00Z",
            format!(
                "<!-- fabrica:attempt v=1 type=feedback count={max_u32} head={SHA_A} credits=0.5 -->"
            ),
        );
        let comment_overflow = make_comment(
            "c-count-overflow",
            "octo-agent-alejandro[bot]",
            Some(ActorUserType::Bot),
            AuthorAssociation::Contributor,
            "2026-12-10T12:05:00Z",
            format!(
                "<!-- fabrica:attempt v=1 type=feedback count={overflow_u32} head={SHA_A} credits=1.25 -->"
            ),
        );
        let comment_leading_zero = make_comment(
            "c-count-leading-zero",
            "octo-agent-alejandro[bot]",
            Some(ActorUserType::Bot),
            AuthorAssociation::Contributor,
            "2026-12-10T12:06:00Z",
            format!(
                "<!-- fabrica:attempt v=1 type=feedback count=01 head={SHA_A} credits=0.25 -->"
            ),
        );

        let eval = evaluate_pr_attempt_counts(
            "octo-agent-alejandro[bot]",
            SHA_A,
            &[
                comment_valid_max.clone(),
                comment_overflow.clone(),
                comment_leading_zero.clone(),
            ],
            &[],
            &[],
            &policy,
        );

        // Only `count=u32::MAX` is accepted; overflow and leading-zero counts are rejected
        // with `MissingRequiredField` telemetry and contribute zero attempts and zero credits.
        assert_eq!(eval.counts.feedback_attempts, 1);
        assert!((eval.counts.cumulative_credits - 0.5).abs() < 1e-6);
        assert!(eval.verified_feedback_comment_ids.contains("c-count-max"));
        assert!(
            !eval
                .verified_feedback_comment_ids
                .contains("c-count-overflow")
        );
        assert!(
            !eval
                .lifetime_verified_feedback_comment_ids
                .contains("c-count-overflow")
        );
        assert_eq!(eval.rejections.len(), 2);
        assert_eq!(eval.rejections[0].comment_id, "c-count-overflow");
        assert_eq!(
            eval.rejections[0].rejection.reason_code,
            MarkerRejectionReason::MissingRequiredField
        );
        assert_eq!(eval.rejections[1].comment_id, "c-count-leading-zero");
        assert_eq!(
            eval.rejections[1].rejection.reason_code,
            MarkerRejectionReason::MissingRequiredField
        );

        // Feedback eligibility and standalone typed parsing agree on all three boundary inputs.
        assert!(comment_has_verified_author_feedback_marker(
            "octo-agent-alejandro[bot]",
            &comment_valid_max,
            None,
            &policy,
        ));
        assert!(!comment_has_verified_author_feedback_marker(
            "octo-agent-alejandro[bot]",
            &comment_overflow,
            None,
            &policy,
        ));
        assert!(!comment_has_verified_author_feedback_marker(
            "octo-agent-alejandro[bot]",
            &comment_leading_zero,
            None,
            &policy,
        ));
        assert_eq!(parse_attempt_markers(&comment_valid_max.body).len(), 1);
        assert_eq!(
            parse_attempt_markers(&comment_valid_max.body)[0].count,
            max_u32
        );
        assert_eq!(
            parse_attempt_markers(&comment_overflow.body),
            Vec::<AttemptMarker>::new()
        );
        assert_eq!(
            parse_attempt_markers(&comment_leading_zero.body),
            Vec::<AttemptMarker>::new()
        );
    }
}
