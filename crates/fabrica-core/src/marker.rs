//! Shared ADR 0016 GitHub HTML comment marker protocol, Markdown-stripping parser,
//! formatter, and three-tier trust-boundary evaluator.
//!
//! All GitHub-persisted `<!-- fabrica:* -->` markers pass through the five-step deterministic
//! pipeline defined in ADR 0016:
//! 1. Line-ending normalization (LF and CRLF) with exact byte spans.
//! 2. Non-executable Markdown stripping (`CommonMark` §4.5 fenced code blocks, blockquote
//!    isolation via `^ {0,3}>`, and multi-line HTML comment suppression).
//! 3. Standalone-line anchoring (`^ {0,3}<!--`), 1,024-byte line cap, strict Form A / Form B
//!    grammar, `--` prohibition, duplicate-key rejection, and version validation.
//! 4. Marker surface eligibility verification (`MarkerSurface`).
//! 5. Trust-tier authorship and scope verification (`TrustedActorPolicy`, `verify_trace_anchor`,
//!    `verify_backlog_delimiters`).

use crate::attempt::AuthorAssociation;
use crate::backlog::is_valid_github_login;
use crate::convergence::{PrReviewThread, extract_github_suggestion_blocks};
use crate::decomposition::TriggerSource;
use crate::diagnostics::is_bot_login;
use crate::markdown::{MarkdownFence, detect_opening_fence};
use crate::output::DiffSide;
use crate::secret::SecretRedactor;
use crate::telemetry::{compute_issue_trace_id, sha256_hex};
use chrono::{DateTime, Utc};
use pulldown_cmark::{Event, Options, Parser, Tag};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::LazyLock;

pub mod delivery;

/// Maximum permitted UTF-8 byte length for a candidate marker line (ADR 0016 Section 1).
pub const MAX_MARKER_LINE_BYTES: usize = 1024;

/// Maximum permitted UTF-8 byte length for `<kind>` or `<scope>` (ADR 0016 Section 1).
pub const MAX_MARKER_KIND_BYTES: usize = 48;

/// Maximum permitted UTF-8 byte length for a Form A key name (ADR 0016 Section 1).
pub const MAX_MARKER_KEY_BYTES: usize = 32;

/// Maximum permitted UTF-8 byte length for `marker.rejected` diagnostic `details` (ADR 0016 Section 4).
pub const MAX_REJECTION_DETAILS_BYTES: usize = 256;

/// Canonical schema version for all active v1 Form A markers.
pub const CANONICAL_MARKER_VERSION: u32 = 1;

static CLOSING_ISSUE_LINK_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(?:close[sd]?|fix(?:e[sd])?|resolve[sd]?):?\s+(?:([A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+))?#([1-9][0-9]*)\b",
    )
    .expect("valid closing issue-link regex")
});

/// ADR 0016 Section 3 three-tier trust classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrustTier {
    /// Tier 1: runner-authored workflow state markers (`is_trusted_runner`).
    RunnerState,
    /// Tier 2: authorized human commands and sign-offs (`is_authorized_human`).
    AuthorizedHuman,
    /// Tier 3: authoritative structural delimiters (`fabrica:backlog:start/end`).
    Structural,
}

impl TrustTier {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RunnerState => "runner_state",
            Self::AuthorizedHuman => "authorized_human",
            Self::Structural => "structural",
        }
    }
}

impl fmt::Display for TrustTier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// GitHub Markdown surface on which a marker was observed (ADR 0016 Section 4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MarkerSurface {
    IssueBody,
    IssueComment,
    PrBody,
    PrComment,
    PrReview,
    PrReviewComment,
    BacklogBody,
    SecurityAdvisory,
}

impl MarkerSurface {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::IssueBody => "issue_body",
            Self::IssueComment => "issue_comment",
            Self::PrBody => "pr_body",
            Self::PrComment => "pr_comment",
            Self::PrReview => "pr_review",
            Self::PrReviewComment => "pr_review_comment",
            Self::BacklogBody => "backlog_body",
            Self::SecurityAdvisory => "security_advisory",
        }
    }

    pub const fn is_comment(self) -> bool {
        matches!(
            self,
            Self::IssueComment | Self::PrComment | Self::PrReview | Self::PrReviewComment
        )
    }
}

impl fmt::Display for MarkerSurface {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Closed `reason_code` enum for `marker.rejected` NDJSON telemetry (ADR 0016 Section 4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MarkerRejectionReason {
    MalformedSyntax,
    DuplicateKey,
    UnsupportedVersion,
    MissingRequiredField,
    InvalidSurface,
    UntrustedAuthor,
    BotNotAllowed,
    ScopeMismatch,
    DuplicateMarker,
}

impl MarkerRejectionReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MalformedSyntax => "malformed_syntax",
            Self::DuplicateKey => "duplicate_key",
            Self::UnsupportedVersion => "unsupported_version",
            Self::MissingRequiredField => "missing_required_field",
            Self::InvalidSurface => "invalid_surface",
            Self::UntrustedAuthor => "untrusted_author",
            Self::BotNotAllowed => "bot_not_allowed",
            Self::ScopeMismatch => "scope_mismatch",
            Self::DuplicateMarker => "duplicate_marker",
        }
    }
}

impl fmt::Display for MarkerRejectionReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Entity classification for `marker.rejected` NDJSON telemetry (ADR 0016 Section 4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MarkerEntityType {
    Issue,
    Pr,
    Advisory,
}

impl MarkerEntityType {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Issue => "issue",
            Self::Pr => "pr",
            Self::Advisory => "advisory",
        }
    }
}

impl fmt::Display for MarkerEntityType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Canonical syntactic form of a GitHub HTML comment marker (ADR 0016 Section 1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MarkerForm {
    /// Form A: `<!-- fabrica:<kind> v=<int> <key>=<value> ... -->`.
    KeyValue,
    /// Form B: `<!-- fabrica:<scope>:start -->` / `<!-- fabrica:<scope>:end -->`.
    Delimiter,
}

/// Boundary direction for a Form B structural delimiter marker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DelimiterBoundary {
    Start,
    End,
}

impl DelimiterBoundary {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::End => "end",
        }
    }
}

impl fmt::Display for DelimiterBoundary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Active catalog of GitHub-persisted marker kinds governed by ADR 0016 Section 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum KnownMarkerKind {
    Attempt,
    Trace,
    ReviewClaim,
    PairedHold,
    Suggestion,
    Idempotency,
    TestValidity,
    Decomposition,
    DecompositionDeclined,
    Lineage,
    SecurityFinding,
    /// Reserved `fabrica:human-*` Tier 2 command/sign-off marker family.
    HumanCommand,
    Backlog,
}

pub use KnownMarkerKind as MarkerKind;

impl KnownMarkerKind {
    /// Resolves a parsed `<kind>` or `<scope>` string into a catalog entry.
    pub fn from_kind(kind: &str) -> Option<Self> {
        match kind {
            "attempt" => Some(Self::Attempt),
            "trace" => Some(Self::Trace),
            "review-claim" => Some(Self::ReviewClaim),
            "paired-hold" => Some(Self::PairedHold),
            "suggestion" => Some(Self::Suggestion),
            "idempotency" => Some(Self::Idempotency),
            "test-validity" => Some(Self::TestValidity),
            "decomposition" => Some(Self::Decomposition),
            "decomposition-declined" => Some(Self::DecompositionDeclined),
            "lineage" => Some(Self::Lineage),
            "security-finding" => Some(Self::SecurityFinding),
            "backlog" => Some(Self::Backlog),
            other if other.starts_with("human-") && other.len() > "human-".len() => {
                Some(Self::HumanCommand)
            }
            _ => None,
        }
    }

    pub const fn form(self) -> MarkerForm {
        match self {
            Self::Backlog => MarkerForm::Delimiter,
            Self::Attempt
            | Self::Trace
            | Self::ReviewClaim
            | Self::PairedHold
            | Self::Suggestion
            | Self::Idempotency
            | Self::TestValidity
            | Self::Decomposition
            | Self::DecompositionDeclined
            | Self::Lineage
            | Self::SecurityFinding
            | Self::HumanCommand => MarkerForm::KeyValue,
        }
    }

    pub const fn trust_tier(self) -> TrustTier {
        match self {
            Self::Attempt
            | Self::Trace
            | Self::ReviewClaim
            | Self::PairedHold
            | Self::Suggestion
            | Self::Idempotency
            | Self::TestValidity
            | Self::Decomposition
            | Self::DecompositionDeclined
            | Self::Lineage
            | Self::SecurityFinding => TrustTier::RunnerState,
            Self::HumanCommand => TrustTier::AuthorizedHuman,
            Self::Backlog => TrustTier::Structural,
        }
    }

    /// Returns whether this marker kind allows omitting `v=` on read (defaulting to `v=1`)
    /// per ADR 0016's legacy ADR 0003 compatibility exception.
    pub const fn allows_implicit_v1(self) -> bool {
        matches!(self, Self::Attempt | Self::Trace)
    }

    /// Returns the closed set of GitHub surfaces permitted for this marker kind.
    pub const fn allowed_surfaces(self) -> &'static [MarkerSurface] {
        match self {
            Self::Attempt | Self::ReviewClaim | Self::PairedHold => &[MarkerSurface::PrComment],
            Self::Suggestion => &[MarkerSurface::PrReviewComment],
            Self::Trace | Self::TestValidity => &[MarkerSurface::PrBody],
            Self::Idempotency => &[
                MarkerSurface::IssueBody,
                MarkerSurface::IssueComment,
                MarkerSurface::PrBody,
                MarkerSurface::PrComment,
                MarkerSurface::PrReview,
                MarkerSurface::SecurityAdvisory,
            ],
            Self::Decomposition | Self::DecompositionDeclined => &[MarkerSurface::IssueComment],
            Self::Lineage => &[MarkerSurface::IssueBody],
            Self::SecurityFinding => &[MarkerSurface::SecurityAdvisory, MarkerSurface::IssueBody],
            Self::HumanCommand => &[MarkerSurface::IssueComment, MarkerSurface::PrComment],
            Self::Backlog => &[MarkerSurface::BacklogBody],
        }
    }

    pub fn is_allowed_on_surface(self, surface: MarkerSurface) -> bool {
        self.allowed_surfaces().contains(&surface)
    }
}

/// ADR 0030 receipt reconstructed from the live PR and native label events.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PairedHold<'a> {
    pub pr: u64,
    pub issue: u64,
    pub head: &'a str,
    pub pr_event: u64,
    pub issue_event: u64,
    pub agent: &'a str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoldPurpose {
    Escalation,
    HumanMerge,
    ManualOnly,
}

impl PairedHold<'_> {
    /// Classify only canonical comments reconstructed from the native events.
    pub fn purpose(&self, body: &str) -> Option<HoldPurpose> {
        [
            HoldPurpose::Escalation,
            HoldPurpose::HumanMerge,
            HoldPurpose::ManualOnly,
        ]
        .into_iter()
        .find(|purpose| {
            self.comment_for(*purpose)
                .is_ok_and(|expected| body.lines().eq(expected.lines()))
        })
    }

    pub fn comment(&self) -> Result<String, MarkerFormatError> {
        self.comment_for(HoldPurpose::Escalation)
    }

    pub fn comment_for(&self, purpose: HoldPurpose) -> Result<String, MarkerFormatError> {
        if !is_valid_sha40(self.head) {
            return Err(MarkerFormatError::InvalidValue {
                key: "head".into(),
                value: self.head.into(),
            });
        }
        let marker = format_kv_marker(
            "paired-hold",
            CANONICAL_MARKER_VERSION,
            &[
                ("pr", &self.pr.to_string()),
                ("issue", &self.issue.to_string()),
                ("head", self.head),
                ("pr_event", &self.pr_event.to_string()),
                ("issue_event", &self.issue_event.to_string()),
            ],
        )?;
        let suffix = match purpose {
            HoldPurpose::Escalation => "",
            HoldPurpose::HumanMerge => " Stage 6 human merge handoff.",
            HoldPurpose::ManualOnly => " Stage 6 manual merge only; no paired release.",
        };
        Ok(format!(
            "Paired `needs-human` with issue #{}.{suffix}\n\n{marker}",
            self.issue
        ))
    }
}

/// Exact byte offsets of a logical line inside the source Markdown string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ByteSpan {
    /// Start byte offset of the line in the source string.
    pub start: usize,
    /// End byte offset of the line content (excluding trailing `\r` / `\n`).
    pub content_end: usize,
    /// End byte offset of the line including its line terminator (`\n` or `\r\n`).
    pub end: usize,
    /// 1-based line number in the source string.
    pub line_number: usize,
}

/// A line surviving ADR 0016 Steps 1–2 non-executable Markdown stripping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExecutableLine<'a> {
    /// Line content without trailing `\r` or `\n`.
    pub text: &'a str,
    /// Exact byte span in the original Markdown body.
    pub span: ByteSpan,
}

/// Parsed payload of a validated GitHub HTML comment marker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "form", rename_all = "snake_case")]
pub enum MarkerPayload {
    KeyValue {
        version: u32,
        fields: BTreeMap<String, String>,
    },
    Delimiter {
        boundary: DelimiterBoundary,
    },
}

/// A GitHub HTML comment marker that passed ADR 0016 Steps 1–4 (and optionally Step 5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParsedMarker {
    pub kind: String,
    pub known_kind: KnownMarkerKind,
    pub trust_tier: TrustTier,
    pub surface: MarkerSurface,
    pub payload: MarkerPayload,
    pub span: ByteSpan,
}

impl ParsedMarker {
    /// Returns the Form A version if this is a key-value marker.
    pub const fn version(&self) -> Option<u32> {
        match &self.payload {
            MarkerPayload::KeyValue { version, .. } => Some(*version),
            MarkerPayload::Delimiter { .. } => None,
        }
    }

    /// Returns a Form A field value by key, if present.
    pub fn field(&self, key: &str) -> Option<&str> {
        match &self.payload {
            MarkerPayload::KeyValue { fields, .. } => fields.get(key).map(String::as_str),
            MarkerPayload::Delimiter { .. } => None,
        }
    }

    /// Returns the Form A field map if this is a key-value marker.
    pub const fn fields(&self) -> Option<&BTreeMap<String, String>> {
        match &self.payload {
            MarkerPayload::KeyValue { fields, .. } => Some(fields),
            MarkerPayload::Delimiter { .. } => None,
        }
    }

    /// Returns the Form B boundary (`start` or `end`) if this is a delimiter marker.
    pub const fn delimiter_boundary(&self) -> Option<DelimiterBoundary> {
        match &self.payload {
            MarkerPayload::Delimiter { boundary } => Some(*boundary),
            MarkerPayload::KeyValue { .. } => None,
        }
    }
}

/// Structured fail-closed rejection produced by the ADR 0016 parsing/verification pipeline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarkerRejection {
    /// Parsed `<kind>` (or `"unknown"` if `<kind>` itself failed syntax validation, capped at 48 bytes).
    pub marker_kind: String,
    pub trust_tier: TrustTier,
    pub surface: MarkerSurface,
    pub reason_code: MarkerRejectionReason,
    /// Bounded diagnostic message (`<= 256` bytes), never echoing raw untrusted body text.
    pub details: String,
    pub span: ByteSpan,
}

impl MarkerRejection {
    /// Converts this rejection into a redacted, telemetry-ready `marker.rejected` payload.
    pub fn to_telemetry_event(
        &self,
        entity_type: MarkerEntityType,
        entity_number: Option<u64>,
        comment_id: Option<String>,
        actor: Option<&str>,
        redactor: &SecretRedactor,
    ) -> MarkerRejectedEvent {
        let actor = actor
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("unknown")
            .to_string();
        MarkerRejectedEvent {
            marker_kind: self.marker_kind.clone(),
            trust_tier: self.trust_tier,
            surface: self.surface,
            entity_type,
            entity_number,
            comment_id,
            actor,
            reason_code: self.reason_code,
            details: format_rejection_details(&self.details, redactor),
        }
    }
}

/// Per-poll-cycle deduplication key for `marker.rejected` events (ADR 0016 Section 4).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MarkerRejectionDedupKey {
    pub entity_type: MarkerEntityType,
    pub entity_number: Option<u64>,
    pub comment_id: Option<String>,
    pub marker_kind: String,
    pub reason_code: MarkerRejectionReason,
}

/// Canonical `marker.rejected` NDJSON event payload (ADR 0016 Section 4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarkerRejectedEvent {
    pub marker_kind: String,
    pub trust_tier: TrustTier,
    pub surface: MarkerSurface,
    pub entity_type: MarkerEntityType,
    pub entity_number: Option<u64>,
    pub comment_id: Option<String>,
    pub actor: String,
    pub reason_code: MarkerRejectionReason,
    pub details: String,
}

impl MarkerRejectedEvent {
    /// Returns the ADR 0016 Section 4 per-poll-cycle deduplication key.
    pub fn dedup_key(&self) -> MarkerRejectionDedupKey {
        MarkerRejectionDedupKey {
            entity_type: self.entity_type,
            entity_number: self.entity_number,
            comment_id: self.comment_id.clone(),
            marker_kind: self.marker_kind.clone(),
            reason_code: self.reason_code,
        }
    }
}

/// Scrubs and bounds `details` to [`MAX_REJECTION_DETAILS_BYTES`] UTF-8 bytes without splitting a
/// multi-byte character.
pub fn format_rejection_details(details: &str, redactor: &SecretRedactor) -> String {
    let redacted = redactor.redact(details);
    truncate_utf8(&redacted, MAX_REJECTION_DETAILS_BYTES).to_string()
}

/// Result of extracting markers from a Markdown body.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MarkerExtractionResult {
    pub markers: Vec<ParsedMarker>,
    pub rejections: Vec<MarkerRejection>,
}

/// Errors returned when formatting a canonical marker comment line (ADR 0016 Section 1).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MarkerFormatError {
    #[error("invalid marker kind '{0}'")]
    InvalidKind(String),

    #[error("invalid marker version {0} (expected {CANONICAL_MARKER_VERSION})")]
    InvalidVersion(u32),

    #[error("invalid marker key '{0}'")]
    InvalidKey(String),

    #[error("invalid marker value for key '{key}': '{value}'")]
    InvalidValue { key: String, value: String },

    #[error("duplicate marker key '{0}'")]
    DuplicateKey(String),

    #[error("formatted marker line length {len} exceeds {max}-byte ceiling")]
    LineTooLong { len: usize, max: usize },
}

/// GitHub `user.type` classification hydrated on issues, pull requests, and comments.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub enum ActorUserType {
    User,
    Bot,
    Mannequin,
    Organization,
    #[serde(other)]
    Unknown,
}

impl ActorUserType {
    /// Parses a GitHub API `user.type` string (case-insensitive), failing closed to `Unknown`.
    pub fn from_github_str(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "user" => Self::User,
            "bot" => Self::Bot,
            "mannequin" => Self::Mannequin,
            "organization" => Self::Organization,
            _ => Self::Unknown,
        }
    }
}

/// Authoritative repository permission returned by
/// `GET /repos/{owner}/{repo}/collaborators/{login}/permission`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CollaboratorPermission {
    None,
    Read,
    Triage,
    Write,
    Maintain,
    Admin,
}

impl CollaboratorPermission {
    /// Returns `true` for `write`, `maintain`, or `admin` repository permissions.
    pub const fn has_write_access(self) -> bool {
        matches!(self, Self::Write | Self::Maintain | Self::Admin)
    }

    /// Parses a GitHub collaborator permission string (case-insensitive).
    pub fn from_github_str(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "admin" => Some(Self::Admin),
            "maintain" => Some(Self::Maintain),
            "write" => Some(Self::Write),
            "triage" => Some(Self::Triage),
            "read" => Some(Self::Read),
            "none" => Some(Self::None),
            _ => None,
        }
    }
}

/// Actor metadata evaluated by ADR 0016's Tier 1 (`is_trusted_runner`) and Tier 2
/// (`is_authorized_human`) trust predicates.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarkerActor {
    pub login: String,
    pub user_type: Option<ActorUserType>,
    pub author_association: Option<AuthorAssociation>,
    pub collaborator_permission: Option<CollaboratorPermission>,
}

impl MarkerActor {
    /// Constructs a `MarkerActor` with minimal login metadata (all optional signals `None`).
    pub fn new(login: impl Into<String>) -> Self {
        Self {
            login: login.into(),
            user_type: None,
            author_association: None,
            collaborator_permission: None,
        }
    }

    #[must_use]
    pub const fn with_user_type(mut self, user_type: ActorUserType) -> Self {
        self.user_type = Some(user_type);
        self
    }

    #[must_use]
    pub const fn with_author_association(mut self, association: AuthorAssociation) -> Self {
        self.author_association = Some(association);
        self
    }

    #[must_use]
    pub const fn with_collaborator_permission(
        mut self,
        permission: CollaboratorPermission,
    ) -> Self {
        self.collaborator_permission = Some(permission);
        self
    }

    /// Returns `true` if the actor is identified as a bot by `[bot]` login suffix or `user.type`.
    pub fn is_bot(&self) -> bool {
        is_bot_login(&self.login) || matches!(self.user_type, Some(ActorUserType::Bot))
    }

    /// Returns `true` if `user_type` is explicitly `Some(ActorUserType::User)` and the login does
    /// not carry a `[bot]` suffix (required for ADR 0016 Tier 1 collaborator fallback).
    pub fn is_explicit_non_bot_user(&self) -> bool {
        !is_bot_login(&self.login) && matches!(self.user_type, Some(ActorUserType::User))
    }

    /// Returns `true` if the actor is a non-bot `User` (or `user_type` was omitted by GitHub and
    /// the login does not carry a `[bot]` suffix, as permitted for ADR 0016 Tier 2).
    pub fn is_non_bot_user(&self) -> bool {
        !is_bot_login(&self.login) && matches!(self.user_type, None | Some(ActorUserType::User))
    }
}

/// Pure, I/O-free trust policy implementing ADR 0016 Section 3 Tier 1 & Tier 2 verification.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrustedActorPolicy {
    self_login: String,
    trusted_logins: BTreeSet<String>,
    excluded_human_logins: BTreeSet<String>,
    write_authorized_logins: BTreeSet<String>,
}

impl TrustedActorPolicy {
    /// Builds a trust policy with the runner's own authenticated `self_login` and an explicit
    /// trusted pool allowlist (`agents.trusted_logins` / `FABRICA_TRUSTED_AGENT_LOGINS` /
    /// `--trusted-agent-login`). All comparisons are ASCII case-insensitive.
    pub fn new<I, S>(self_login: impl Into<String>, trusted_logins: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let self_login = normalize_login(&self_login.into());
        let trusted_logins = trusted_logins
            .into_iter()
            .map(|s| normalize_login(s.as_ref()))
            .filter(|s| !s.is_empty())
            .collect();
        Self {
            self_login,
            trusted_logins,
            excluded_human_logins: BTreeSet::new(),
            write_authorized_logins: BTreeSet::new(),
        }
    }

    /// Attaches a set of logins known to hold live repository `write`, `maintain`, or `admin`
    /// permission (for example, from a per-poll-cycle collaborator permission cache).
    #[must_use]
    pub fn with_write_authorized_logins<I, S>(mut self, logins: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        self.write_authorized_logins = logins
            .into_iter()
            .map(|s| normalize_login(s.as_ref()))
            .filter(|s| !s.is_empty())
            .collect();
        self
    }

    /// Attaches additional logins excluded from Tier 2 authorized-human commands.
    #[must_use]
    pub fn with_excluded_human_logins<I, S>(mut self, logins: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        self.excluded_human_logins = logins
            .into_iter()
            .map(|s| normalize_login(s.as_ref()))
            .filter(|s| !s.is_empty())
            .collect();
        self
    }

    pub fn self_login(&self) -> &str {
        &self.self_login
    }

    pub const fn trusted_logins(&self) -> &BTreeSet<String> {
        &self.trusted_logins
    }

    pub fn is_self(&self, login: &str) -> bool {
        let normalized = normalize_login(login);
        !self.self_login.is_empty() && normalized == self.self_login
    }

    pub fn is_in_trusted_pool(&self, login: &str) -> bool {
        let normalized = normalize_login(login);
        !normalized.is_empty()
            && (self.is_self(&normalized) || self.trusted_logins.contains(&normalized))
    }

    fn is_excluded_from_human_tier(&self, login: &str) -> bool {
        let normalized = normalize_login(login);
        !normalized.is_empty()
            && (self.is_in_trusted_pool(&normalized)
                || self.excluded_human_logins.contains(&normalized))
    }

    fn has_live_write_permission(&self, actor: &MarkerActor) -> bool {
        if let Some(permission) = actor.collaborator_permission {
            return permission.has_write_access();
        }
        let normalized = normalize_login(&actor.login);
        !normalized.is_empty() && self.write_authorized_logins.contains(&normalized)
    }

    /// ADR 0016 Section 3 Tier 1 predicate (`is_trusted_runner`).
    ///
    /// Evaluates `true` iff at least one holds:
    /// - `actor.login` matches `self_login` (case-insensitive), OR
    /// - `actor.login` is listed in `trusted_logins` (case-insensitive), OR
    /// - `actor` is an explicit non-bot `User` (`!is_bot_login` and `user_type == Some(User)`)
    ///   with verified live repository `write`, `maintain`, or `admin` permission.
    ///
    /// Any unlisted `[bot]` account fails closed even if `author_association` or permissions are
    /// present. `author_association: CONTRIBUTOR` or `NONE` never grants trust on its own.
    pub fn is_trusted_runner(&self, actor: &MarkerActor) -> bool {
        self.verify_trusted_runner(actor).is_ok()
    }

    /// Evaluates Tier 1 trust, returning [`MarkerRejectionReason::UntrustedAuthor`] on failure.
    pub fn verify_trusted_runner(&self, actor: &MarkerActor) -> Result<(), MarkerRejectionReason> {
        let normalized = normalize_login(&actor.login);
        if normalized.is_empty() {
            return Err(MarkerRejectionReason::UntrustedAuthor);
        }

        if self.is_in_trusted_pool(&normalized) {
            return Ok(());
        }

        if actor.is_explicit_non_bot_user() && self.has_live_write_permission(actor) {
            return Ok(());
        }

        Err(MarkerRejectionReason::UntrustedAuthor)
    }

    /// ADR 0016 Section 3 Tier 2 predicate (`is_authorized_human`).
    ///
    /// Evaluates `true` iff ALL of the following hold:
    /// - `actor` is a non-bot `User` (`!is_bot` and `user_type` is `User` or omitted),
    /// - `actor.login` is not `self_login`, not in `trusted_logins`, and not in
    ///   `excluded_human_logins`, AND
    /// - `actor` holds verified live repository `write`, `maintain`, or `admin` permission
    ///   (`author_association` alone is never sufficient).
    pub fn is_authorized_human(&self, actor: &MarkerActor) -> bool {
        self.verify_authorized_human(actor).is_ok()
    }

    /// Evaluates Tier 2 human authorization, distinguishing [`MarkerRejectionReason::BotNotAllowed`]
    /// (for `[bot]` accounts, `user.type == Bot`, and configured agent logins) from
    /// [`MarkerRejectionReason::UntrustedAuthor`].
    pub fn verify_authorized_human(
        &self,
        actor: &MarkerActor,
    ) -> Result<(), MarkerRejectionReason> {
        let normalized = normalize_login(&actor.login);
        if normalized.is_empty() {
            return Err(MarkerRejectionReason::UntrustedAuthor);
        }

        if actor.is_bot() || self.is_excluded_from_human_tier(&normalized) {
            return Err(MarkerRejectionReason::BotNotAllowed);
        }

        if !actor.is_non_bot_user() {
            return Err(MarkerRejectionReason::UntrustedAuthor);
        }

        if !self.has_live_write_permission(actor) {
            return Err(MarkerRejectionReason::UntrustedAuthor);
        }

        Ok(())
    }
}

/// Top-level convenience wrapper for [`TrustedActorPolicy::is_trusted_runner`].
pub fn is_trusted_runner(actor: &MarkerActor, policy: &TrustedActorPolicy) -> bool {
    policy.is_trusted_runner(actor)
}

/// Unlike general Tier 1 trust, repository permissions alone never authorize a peer edit.
pub fn is_trusted_peer_agent(
    actor: &MarkerActor,
    pr_author: &str,
    self_login: &str,
    trusted_logins: impl IntoIterator<Item = impl AsRef<str>>,
) -> bool {
    let login = actor.login.trim();
    !login.is_empty()
        && !login.eq_ignore_ascii_case(pr_author.trim())
        && !login.eq_ignore_ascii_case(self_login.trim())
        && trusted_logins
            .into_iter()
            .any(|peer| login.eq_ignore_ascii_case(peer.as_ref().trim()))
}

/// Top-level convenience wrapper for [`TrustedActorPolicy::is_authorized_human`].
pub fn is_authorized_human(actor: &MarkerActor, policy: &TrustedActorPolicy) -> bool {
    policy.is_authorized_human(actor)
}

/// Returns `true` if `kind` matches `^[a-z][a-z0-9-]*$` and is at most 48 UTF-8 bytes.
pub fn is_valid_marker_kind(kind: &str) -> bool {
    let bytes = kind.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_MARKER_KIND_BYTES {
        return false;
    }
    bytes[0].is_ascii_lowercase()
        && bytes[1..]
            .iter()
            .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Returns `true` if `key` matches `^[a-z][a-z0-9_]*$` and is at most 32 UTF-8 bytes.
pub fn is_valid_marker_key(key: &str) -> bool {
    let bytes = key.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_MARKER_KEY_BYTES {
        return false;
    }
    bytes[0].is_ascii_lowercase()
        && bytes[1..]
            .iter()
            .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// Returns `true` if `value` matches `^[A-Za-z0-9._:@/#\[\]-]+$` and does not contain `--`.
pub fn is_valid_marker_value(value: &str) -> bool {
    !value.is_empty()
        && !value.contains("--")
        && value.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'.' | b'_' | b':' | b'@' | b'/' | b'#' | b'[' | b']' | b'-'
                )
        })
}

/// Formats a canonical Form A versioned key-value marker line (`<!-- fabrica:<kind> v=<int> ... -->`)
/// after validating kind, version, key uniqueness, value alphabet, `--` prohibition, and the
/// 1,024-byte ceiling.
pub fn format_kv_marker(
    kind: &str,
    version: u32,
    fields: &[(&str, &str)],
) -> Result<String, MarkerFormatError> {
    if !is_valid_marker_kind(kind) || kind == "output" || kind == "backlog" {
        return Err(MarkerFormatError::InvalidKind(kind.to_string()));
    }
    if version != CANONICAL_MARKER_VERSION {
        return Err(MarkerFormatError::InvalidVersion(version));
    }

    let mut seen_keys = BTreeSet::new();
    seen_keys.insert("v");

    let mut parts = Vec::with_capacity(fields.len() + 1);
    parts.push(format!("v={version}"));

    for &(key, value) in fields {
        if !is_valid_marker_key(key) {
            return Err(MarkerFormatError::InvalidKey(key.to_string()));
        }
        if !seen_keys.insert(key) {
            return Err(MarkerFormatError::DuplicateKey(key.to_string()));
        }
        if !is_valid_marker_value(value) {
            return Err(MarkerFormatError::InvalidValue {
                key: key.to_string(),
                value: value.to_string(),
            });
        }
        parts.push(format!("{key}={value}"));
    }

    let formatted = format!("<!-- fabrica:{kind} {} -->", parts.join(" "));
    if formatted.len() > MAX_MARKER_LINE_BYTES {
        return Err(MarkerFormatError::LineTooLong {
            len: formatted.len(),
            max: MAX_MARKER_LINE_BYTES,
        });
    }
    Ok(formatted)
}

pub(crate) fn proposal_parent(id: &str) -> Option<u64> {
    let (parent, suffix) = id.strip_prefix("dec-")?.split_once('-')?;
    if !is_valid_lower_hex(suffix, 8) {
        return None;
    }
    parse_positive_u64(parent)
}

fn check_marker_field(key: &str, value: &str, valid: bool) -> Result<(), MarkerFormatError> {
    if !valid {
        return Err(MarkerFormatError::InvalidValue {
            key: key.into(),
            value: value.into(),
        });
    }
    Ok(())
}

pub fn format_decomposition_marker(
    id: &str,
    hash: &str,
    trigger: TriggerSource,
    depth: u32,
) -> Result<String, MarkerFormatError> {
    check_marker_field("id", id, proposal_parent(id).is_some())?;
    check_marker_field("hash", hash, is_valid_lower_hex(hash, 12))?;
    check_marker_field("depth", &depth.to_string(), (1..=2).contains(&depth))?;
    let trigger = match trigger {
        TriggerSource::Stage2TooComplex => "stage2_too_complex",
        TriggerSource::ManualLabel => "manual_label",
        TriggerSource::ProactiveGrooming => "proactive_grooming",
    };
    format_kv_marker(
        "decomposition",
        CANONICAL_MARKER_VERSION,
        &[
            ("id", id),
            ("hash", hash),
            ("trigger", trigger),
            ("state", "proposed"),
            ("depth", &depth.to_string()),
        ],
    )
}

pub fn format_decomposition_declined_marker(
    proposal: &str,
    issue_hash: &str,
    adr_hash: &str,
    by: &str,
    at: DateTime<Utc>,
) -> Result<String, MarkerFormatError> {
    check_marker_field("proposal", proposal, proposal_parent(proposal).is_some())?;
    check_marker_field("issue_hash", issue_hash, is_valid_lower_hex(issue_hash, 12))?;
    check_marker_field("adr_hash", adr_hash, is_valid_lower_hex(adr_hash, 12))?;
    check_marker_field("by", by, is_valid_github_login(by) && !is_bot_login(by))?;
    format_kv_marker(
        "decomposition-declined",
        CANONICAL_MARKER_VERSION,
        &[
            ("proposal", proposal),
            ("issue_hash", issue_hash),
            ("adr_hash", adr_hash),
            ("by", by),
            (
                "at",
                &at.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true),
            ),
        ],
    )
}

pub fn format_lineage_marker(
    parent: u64,
    root: u64,
    depth: u32,
) -> Result<String, MarkerFormatError> {
    check_marker_field("parent", &parent.to_string(), parent != 0)?;
    check_marker_field("root", &root.to_string(), root != 0)?;
    check_marker_field(
        "depth",
        &depth.to_string(),
        matches!(depth, 1 | 2) && (depth == 1) == (parent == root),
    )?;
    format_kv_marker(
        "lineage",
        CANONICAL_MARKER_VERSION,
        &[
            ("parent", &format!("#{parent}")),
            ("root", &format!("#{root}")),
            ("depth", &depth.to_string()),
        ],
    )
}

/// Bind a runner-validated, LF-normalized replacement to the reviewed head and RIGHT range.
pub fn format_suggestion_marker(
    head: &str,
    start: u32,
    end: u32,
    normalized: &str,
) -> Result<String, MarkerFormatError> {
    let head = head.to_ascii_lowercase();
    if !is_valid_sha40(&head) {
        return Err(MarkerFormatError::InvalidValue {
            key: "head".into(),
            value: head,
        });
    }
    if start == 0 || end < start {
        return Err(MarkerFormatError::InvalidValue {
            key: "start/end".into(),
            value: format!("{start}/{end}"),
        });
    }
    format_kv_marker(
        "suggestion",
        CANONICAL_MARKER_VERSION,
        &[
            ("head", &head),
            ("start", &start.to_string()),
            ("end", &end.to_string()),
            ("side", "RIGHT"),
            ("sha256", &sha256_hex(normalized.as_bytes())[..16]),
        ],
    )
}

/// Formats a canonical Form B structural delimiter marker line
/// (`<!-- fabrica:<scope>:start -->` or `<!-- fabrica:<scope>:end -->`).
pub fn format_delimiter_marker(
    scope: &str,
    boundary: DelimiterBoundary,
) -> Result<String, MarkerFormatError> {
    if !is_valid_marker_kind(scope) || scope == "output" {
        return Err(MarkerFormatError::InvalidKind(scope.to_string()));
    }
    let formatted = format!("<!-- fabrica:{scope}:{} -->", boundary.as_str());
    if formatted.len() > MAX_MARKER_LINE_BYTES {
        return Err(MarkerFormatError::LineTooLong {
            len: formatted.len(),
            max: MAX_MARKER_LINE_BYTES,
        });
    }
    Ok(formatted)
}

/// Executes ADR 0016 Steps 1–2: iterates logical LF/CRLF lines with exact byte spans while
/// stripping `CommonMark` §4.5 fenced code blocks, blockquote lines (`^ {0,3}>`), and multi-line
/// HTML comments (`<!-- ... -->`).
///
/// Indented code blocks (`4+` leading spaces or a leading tab) are rejected during Step 3
/// standalone-line anchoring (`^ {0,3}<!--`).
pub fn strip_non_executable_markdown(body: &str) -> Vec<ExecutableLine<'_>> {
    let mut out = Vec::new();
    let mut active_fence: Option<MarkdownFence> = None;
    let mut in_multiline_comment = false;

    for span in iter_line_spans(body) {
        let text = &body[span.start..span.content_end];

        if let Some(fence) = active_fence {
            if fence.is_closed_by(text) {
                active_fence = None;
            }
            continue;
        }

        if in_multiline_comment {
            if let Some(close_pos) = text.find("-->") {
                let after = &text[close_pos + 3..];
                in_multiline_comment = has_unclosed_html_comment(after);
            }
            continue;
        }

        // Blockquote lines (`^ {0,3}>`) are suppressed and MUST NOT open or close top-level
        // fenced code blocks or multi-line HTML comments.
        if is_blockquote_line(text) {
            continue;
        }

        if let Some(fence) = detect_opening_fence(text) {
            active_fence = Some(fence);
            continue;
        }

        if has_unclosed_html_comment(text) {
            in_multiline_comment = true;
            continue;
        }

        out.push(ExecutableLine { text, span });
    }

    out
}

/// Executes ADR 0016 Steps 1–4: strips non-executable Markdown, validates grammar, 1,024-byte
/// line cap, `--` prohibition, unique keys, `v=<int>`, and `MarkerSurface` eligibility.
pub fn extract_markers(body: &str, surface: MarkerSurface) -> MarkerExtractionResult {
    let mut result = MarkerExtractionResult::default();

    for line in strip_non_executable_markdown(body) {
        let Some(after_indent) = strip_up_to_three_spaces(line.text) else {
            // 4+ leading spaces or leading tab: CommonMark indented code block.
            continue;
        };

        if !is_candidate_fabrica_comment(after_indent) {
            continue;
        }

        if line.text.len() > MAX_MARKER_LINE_BYTES {
            let marker_kind = best_effort_kind(after_indent);
            let trust_tier = trust_tier_for_kind(&marker_kind);
            result.rejections.push(MarkerRejection {
                marker_kind,
                trust_tier,
                surface,
                reason_code: MarkerRejectionReason::MalformedSyntax,
                details: format!(
                    "marker line length {} exceeds {MAX_MARKER_LINE_BYTES}-byte ceiling",
                    line.text.len()
                ),
                span: line.span,
            });
            continue;
        }

        match parse_candidate_marker_line(after_indent, surface, line.span) {
            Ok(marker) => result.markers.push(marker),
            Err(rejection) => result.rejections.push(rejection),
        }
    }

    // A malformed second candidate must not leave an otherwise valid peer edit actionable.
    if surface == MarkerSurface::PrReviewComment
        && result.markers.len()
            + result
                .rejections
                .iter()
                .filter(|r| r.marker_kind == "suggestion")
                .count()
            > 1
    {
        for marker in result.markers.drain(..) {
            result.rejections.push(rejection_for(
                &marker,
                MarkerRejectionReason::DuplicateMarker,
                "multiple fabrica:suggestion markers on one review comment",
            ));
        }
    }
    result
}

/// Expected target entity and GitHub surface for ADR 0007 outbox (and other non-companion)
/// `fabrica:idempotency` markers (ADR 0016 Section 3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct IdempotencyTarget {
    /// Exact GitHub Markdown surface where the idempotent artifact must reside.
    pub surface: MarkerSurface,
    /// Exact issue or pull request number where the artifact must reside (`>= 1`).
    pub entity_number: u64,
}

impl IdempotencyTarget {
    #[must_use]
    pub const fn new(surface: MarkerSurface, entity_number: u64) -> Self {
        Self {
            surface,
            entity_number,
        }
    }
}

/// Context supplying entity, role, SHA, and timestamp bindings required by ADR 0016 Step 5
/// per-kind verification in [`extract_verified_markers`].
///
/// Any context field required by a marker kind's ADR 0016 integrity rules is enforced fail-closed
/// (`ScopeMismatch`) when absent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarkerVerificationContext<'a> {
    /// Author of the issue, pull request, comment, or review carrying the marker.
    pub actor: &'a MarkerActor,
    /// Target repository (`owner/repo`), required for `fabrica:trace` verification.
    pub repo: Option<&'a str>,
    /// Issue or pull request number of the entity carrying the marker.
    pub entity_number: Option<u64>,
    /// Authoritative central Backlog Issue number (for `fabrica:trace` exclusion and
    /// `fabrica:backlog` authority binding).
    pub backlog_issue: Option<u64>,
    /// GitHub closing issue numbers filtered to `repo`. Only `None` falls back to Markdown.
    pub closing_issues: Option<&'a [u64]>,
    /// Pull request author login (required for `fabrica:attempt` and `fabrica:review-claim`).
    pub pr_author: Option<&'a str>,
    /// Pull request head 40-hex commit SHA (required for `fabrica:review-claim`,
    /// `fabrica:attempt` `type=review_failure`, and `fabrica:test-validity`).
    pub pr_head_sha: Option<&'a str>,
    pub paired_hold: Option<PairedHold<'a>>,
    /// Live inline range and optional comment commit for `fabrica:suggestion`.
    pub review_thread: Option<&'a PrReviewThread>,
    pub comment_commit_id: Option<&'a str>,
    /// Effective base 40-hex commit SHA (required for `fabrica:test-validity`).
    pub effective_base_sha: Option<&'a str>,
    /// Whether the pull request originates from a fork (`head_repo != target_repo`),
    /// required for `fabrica:trace` and `fabrica:test-validity`.
    pub is_fork: Option<bool>,
    /// Timestamp when the comment was created (used for `needs-human` reset windowing,
    /// `fabrica:review-claim` freshness, and Tier 2 human command post-dating).
    pub comment_created_at: Option<DateTime<Utc>>,
    /// Current evaluation timestamp (used for `fabrica:review-claim` freshness).
    pub now: Option<DateTime<Utc>>,
    /// `polling.review_claim_timeout_seconds` window for active `fabrica:review-claim` markers.
    pub review_claim_timeout_seconds: Option<u64>,
    /// Latest authorized `needs-human` label removal timestamp for `fabrica:attempt` reset windowing.
    pub needs_human_reset_at: Option<DateTime<Utc>>,
    /// Trusted `fabrica:decomposition` proposal IDs present on the parent issue (required for
    /// `fabrica:decomposition-declined` and accepted as active-proposal evidence for Tier 2
    /// `fabrica:human-*` proposal commands).
    pub trusted_proposal_ids: Option<&'a [String]>,
    /// Timestamp of the referenced proposal (required with `comment_created_at` for Tier 2
    /// `fabrica:human-*` proposal commands to enforce strict `comment_created_at > proposal_created_at`).
    pub proposal_created_at: Option<DateTime<Utc>>,
    /// Expected active target binding (`proposal`, `head`, or `id`) for Tier 2 `fabrica:human-*`
    /// markers.
    pub expected_target_binding: Option<&'a str>,
    /// Expected `fabrica:idempotency` operation key (required for `fabrica:idempotency`
    /// verification).
    pub expected_idempotency_key: Option<&'a str>,
    /// Independently supplied target surface and entity number for ADR 0007 outbox (and other
    /// non-companion) `fabrica:idempotency` markers.
    pub expected_idempotency_target: Option<IdempotencyTarget>,
    /// Independently pinned delivery scope and verified PR-body trace (ADR 0023).
    pub delivery: Option<(&'a delivery::DeliveryTarget, &'a VerifiedTraceAnchor)>,
    /// Runner-computed 16-hex finding fingerprint (required for `fabrica:security-finding`
    /// verification).
    pub expected_finding_fp: Option<&'a str>,
}

impl<'a> MarkerVerificationContext<'a> {
    /// Creates a minimal context with only `actor` populated; callers should attach entity/scope
    /// bindings via the typed surface constructors or `with_*` builders.
    #[must_use]
    pub const fn new(actor: &'a MarkerActor) -> Self {
        Self {
            actor,
            repo: None,
            entity_number: None,
            backlog_issue: None,
            closing_issues: None,
            pr_author: None,
            pr_head_sha: None,
            paired_hold: None,
            review_thread: None,
            comment_commit_id: None,
            effective_base_sha: None,
            is_fork: None,
            comment_created_at: None,
            now: None,
            review_claim_timeout_seconds: None,
            needs_human_reset_at: None,
            trusted_proposal_ids: None,
            proposal_created_at: None,
            expected_target_binding: None,
            expected_idempotency_key: None,
            expected_idempotency_target: None,
            delivery: None,
            expected_finding_fp: None,
        }
    }

    /// Context constructor for pull request bodies (`MarkerSurface::PrBody`).
    #[must_use]
    pub const fn for_pr_body(actor: &'a MarkerActor, repo: &'a str, is_fork: bool) -> Self {
        Self::new(actor).with_repo(repo).with_is_fork(is_fork)
    }

    /// Context constructor for top-level pull request conversation comments
    /// (`MarkerSurface::PrComment`).
    #[must_use]
    pub const fn for_pr_comment(
        actor: &'a MarkerActor,
        pr_author: &'a str,
        pr_head_sha: &'a str,
    ) -> Self {
        Self::new(actor)
            .with_pr_author(pr_author)
            .with_pr_head_sha(pr_head_sha)
    }

    /// Bind a suggestion to live GitHub thread metadata, not values from the marker.
    #[must_use]
    pub const fn for_pr_review_comment(
        actor: &'a MarkerActor,
        pr_author: &'a str,
        pr_head_sha: &'a str,
        thread: &'a PrReviewThread,
        comment_commit_id: Option<&'a str>,
    ) -> Self {
        Self {
            review_thread: Some(thread),
            comment_commit_id,
            ..Self::for_pr_comment(actor, pr_author, pr_head_sha)
        }
    }

    /// Context constructor for pull request review bodies (`MarkerSurface::PrReview`).
    #[must_use]
    pub const fn for_pr_review(actor: &'a MarkerActor, pr_number: u64) -> Self {
        Self::new(actor).with_entity_number(pr_number)
    }

    /// Context constructor for issue bodies (`MarkerSurface::IssueBody`).
    #[must_use]
    pub const fn for_issue_body(actor: &'a MarkerActor, issue_number: u64) -> Self {
        Self::new(actor).with_entity_number(issue_number)
    }

    /// Context constructor for top-level issue comments (`MarkerSurface::IssueComment`).
    #[must_use]
    pub const fn for_issue_comment(actor: &'a MarkerActor, issue_number: u64) -> Self {
        Self::new(actor).with_entity_number(issue_number)
    }

    /// Context constructor for the authoritative central Backlog Issue body
    /// (`MarkerSurface::BacklogBody`).
    #[must_use]
    pub const fn for_backlog_body(actor: &'a MarkerActor, backlog_issue: u64) -> Self {
        Self::new(actor)
            .with_entity_number(backlog_issue)
            .with_backlog_issue(backlog_issue)
    }

    /// Context constructor for GitHub Repository Security Advisories
    /// (`MarkerSurface::SecurityAdvisory`).
    #[must_use]
    pub const fn for_security_advisory(actor: &'a MarkerActor) -> Self {
        Self::new(actor)
    }

    #[must_use]
    pub const fn with_repo(mut self, repo: &'a str) -> Self {
        self.repo = Some(repo);
        self
    }

    #[must_use]
    pub const fn with_entity_number(mut self, entity_number: u64) -> Self {
        self.entity_number = Some(entity_number);
        self
    }

    #[must_use]
    pub const fn with_backlog_issue(mut self, backlog_issue: u64) -> Self {
        self.backlog_issue = Some(backlog_issue);
        self
    }

    #[must_use]
    pub const fn with_closing_issues(mut self, closing_issues: &'a [u64]) -> Self {
        self.closing_issues = Some(closing_issues);
        self
    }

    #[must_use]
    pub const fn with_pr_author(mut self, pr_author: &'a str) -> Self {
        self.pr_author = Some(pr_author);
        self
    }

    #[must_use]
    pub const fn with_pr_head_sha(mut self, pr_head_sha: &'a str) -> Self {
        self.pr_head_sha = Some(pr_head_sha);
        self
    }

    #[must_use]
    pub const fn with_effective_base_sha(mut self, effective_base_sha: &'a str) -> Self {
        self.effective_base_sha = Some(effective_base_sha);
        self
    }

    #[must_use]
    pub const fn with_is_fork(mut self, is_fork: bool) -> Self {
        self.is_fork = Some(is_fork);
        self
    }

    #[must_use]
    pub const fn with_comment_created_at(mut self, comment_created_at: DateTime<Utc>) -> Self {
        self.comment_created_at = Some(comment_created_at);
        self
    }

    #[must_use]
    pub const fn with_now(mut self, now: DateTime<Utc>) -> Self {
        self.now = Some(now);
        self
    }

    #[must_use]
    pub const fn with_review_claim_timeout_seconds(mut self, timeout_seconds: u64) -> Self {
        self.review_claim_timeout_seconds = Some(timeout_seconds);
        self
    }

    /// Convenience builder setting `comment_created_at`, `now`, and `review_claim_timeout_seconds`
    /// for `fabrica:review-claim` freshness verification.
    #[must_use]
    pub const fn with_review_claim_window(
        mut self,
        comment_created_at: DateTime<Utc>,
        now: DateTime<Utc>,
        timeout_seconds: u64,
    ) -> Self {
        self.comment_created_at = Some(comment_created_at);
        self.now = Some(now);
        self.review_claim_timeout_seconds = Some(timeout_seconds);
        self
    }

    #[must_use]
    pub const fn with_needs_human_reset_at(mut self, reset_at: DateTime<Utc>) -> Self {
        self.needs_human_reset_at = Some(reset_at);
        self
    }

    #[must_use]
    pub const fn with_trusted_proposal_ids(mut self, proposal_ids: &'a [String]) -> Self {
        self.trusted_proposal_ids = Some(proposal_ids);
        self
    }

    #[must_use]
    pub const fn with_proposal_created_at(mut self, proposal_created_at: DateTime<Utc>) -> Self {
        self.proposal_created_at = Some(proposal_created_at);
        self
    }

    #[must_use]
    pub const fn with_expected_target_binding(mut self, target: &'a str) -> Self {
        self.expected_target_binding = Some(target);
        self
    }

    #[must_use]
    pub const fn with_expected_idempotency_key(mut self, key: &'a str) -> Self {
        self.expected_idempotency_key = Some(key);
        self
    }

    #[must_use]
    pub const fn with_expected_idempotency_target(mut self, target: IdempotencyTarget) -> Self {
        self.expected_idempotency_target = Some(target);
        self
    }

    #[must_use]
    pub const fn with_delivery(
        mut self,
        target: &'a delivery::DeliveryTarget,
        trace: &'a VerifiedTraceAnchor,
    ) -> Self {
        self.delivery = Some((target, trace));
        self
    }

    #[must_use]
    pub const fn with_expected_finding_fp(mut self, fp: &'a str) -> Self {
        self.expected_finding_fp = Some(fp);
        self
    }
}

/// Executes the full ADR 0016 five-step pipeline: Steps 1–4 extraction followed by Step 5
/// per-kind required-field, actor role, and entity/SHA/hash/lineage/delimiter verification
/// against `ctx` and `policy`.
///
/// Markers failing any Step 5 check are excluded from `markers` and recorded in `rejections`
/// fail-closed.
pub fn extract_verified_markers(
    body: &str,
    surface: MarkerSurface,
    ctx: &MarkerVerificationContext<'_>,
    policy: &TrustedActorPolicy,
) -> MarkerExtractionResult {
    let extracted = extract_markers(body, surface);
    let mut verified = Vec::with_capacity(extracted.markers.len());
    let mut rejections = extracted.rejections;

    let mut trace_markers = Vec::new();
    let mut backlog_markers = Vec::new();
    let mut idempotency_markers = Vec::new();

    for marker in extracted.markers {
        match marker.known_kind {
            KnownMarkerKind::Trace => trace_markers.push(marker),
            KnownMarkerKind::Backlog => backlog_markers.push(marker),
            KnownMarkerKind::Idempotency => idempotency_markers.push(marker),
            KnownMarkerKind::Attempt => match verify_attempt_marker(&marker, ctx, policy) {
                Ok(true) => verified.push(marker),
                Ok(false) => {}
                Err(rejection) => rejections.push(rejection),
            },
            KnownMarkerKind::ReviewClaim => {
                match verify_review_claim_marker(&marker, ctx, policy) {
                    Ok(()) => verified.push(marker),
                    Err(rejection) => rejections.push(rejection),
                }
            }
            KnownMarkerKind::PairedHold => {
                if !policy.is_in_trusted_pool(&ctx.actor.login) {
                    rejections.push(rejection_for(
                        &marker,
                        MarkerRejectionReason::UntrustedAuthor,
                        "paired hold requires a pool runner",
                    ));
                } else if ctx.paired_hold.is_some_and(|hold| {
                    ctx.actor.login.eq_ignore_ascii_case(hold.agent)
                        && hold.pr > 0
                        && hold.issue > 0
                        && hold.pr_event > 0
                        && hold.issue_event > 0
                        && hold.purpose(body).is_some()
                }) {
                    verified.push(marker);
                } else {
                    rejections.push(rejection_for(
                        &marker,
                        MarkerRejectionReason::ScopeMismatch,
                        "paired hold does not match the current PR and label events",
                    ));
                }
            }
            KnownMarkerKind::Suggestion => {
                match verify_suggestion_marker(body, &marker, ctx, policy) {
                    Ok(()) => verified.push(marker),
                    Err(rejection) => rejections.push(rejection),
                }
            }
            KnownMarkerKind::TestValidity => {
                match verify_test_validity_marker(body, &marker, ctx, policy) {
                    Ok(()) => verified.push(marker),
                    Err(rejection) => rejections.push(rejection),
                }
            }
            KnownMarkerKind::Decomposition => {
                match verify_decomposition_marker(&marker, ctx, policy) {
                    Ok(()) => verified.push(marker),
                    Err(rejection) => rejections.push(rejection),
                }
            }
            KnownMarkerKind::DecompositionDeclined => {
                match verify_decomposition_declined_marker(&marker, ctx, policy) {
                    Ok(()) => verified.push(marker),
                    Err(rejection) => rejections.push(rejection),
                }
            }
            KnownMarkerKind::Lineage => match verify_lineage_marker(&marker, ctx, policy) {
                Ok(()) => verified.push(marker),
                Err(rejection) => rejections.push(rejection),
            },
            KnownMarkerKind::SecurityFinding => {
                match verify_security_finding_marker(&marker, ctx, policy) {
                    Ok(()) => verified.push(marker),
                    Err(rejection) => rejections.push(rejection),
                }
            }
            KnownMarkerKind::HumanCommand => {
                match verify_human_command_marker(&marker, ctx, policy) {
                    Ok(()) => verified.push(marker),
                    Err(rejection) => rejections.push(rejection),
                }
            }
        }
    }

    if !trace_markers.is_empty() {
        verify_trace_markers_step5(
            body,
            trace_markers,
            ctx,
            policy,
            &mut verified,
            &mut rejections,
        );
    }

    if !backlog_markers.is_empty() {
        verify_backlog_markers_step5(backlog_markers, ctx, &mut verified, &mut rejections);
    }

    // Verify `fabrica:idempotency` after companion `fabrica:lineage` / `fabrica:security-finding`
    // markers in the same body so companion-scope checks evaluate against verified markers only.
    for marker in idempotency_markers {
        match verify_idempotency_marker(body, &marker, &verified, ctx, policy) {
            Ok(()) => verified.push(marker),
            Err(rejection) => rejections.push(rejection),
        }
    }

    verified.sort_by_key(|m| m.span.start);
    rejections.sort_by_key(|r| r.span.start);

    MarkerExtractionResult {
        markers: verified,
        rejections,
    }
}

/// Verified `fabrica:trace` PR body anchor conforming to ADR 0016 Section 1.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifiedTraceAnchor {
    pub version: u32,
    pub issue: u64,
    pub trace_id: String,
    pub claimed_at: DateTime<Utc>,
    pub span: ByteSpan,
}

/// Context required to verify a `fabrica:trace` anchor on a pull request body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraceVerificationContext<'a> {
    /// Target repository (`owner/repo`).
    pub repo: &'a str,
    /// Optional authoritative central Backlog Issue number (rejected if `issue == backlog_issue`).
    pub backlog_issue: Option<u64>,
    /// GitHub closing issue numbers filtered to `repo`. Only `None` falls back to Markdown.
    pub closing_issues: Option<&'a [u64]>,
    /// Whether the pull request originates from a fork (`head_repo != target_repo`).
    pub is_fork: bool,
    /// Author of the pull request.
    pub pr_author: &'a MarkerActor,
}

impl<'a> TraceVerificationContext<'a> {
    #[must_use]
    pub const fn with_closing_issues(mut self, closing_issues: &'a [u64]) -> Self {
        self.closing_issues = Some(closing_issues);
        self
    }
}

/// Result of ADR 0016 `fabrica:trace` verification on a pull request body.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TraceVerificationResult {
    pub anchor: Option<VerifiedTraceAnchor>,
    pub rejections: Vec<MarkerRejection>,
}

/// Extracts and verifies the canonical `fabrica:trace` anchor from a PR body per ADR 0016 Section 1:
/// - Must appear on `MarkerSurface::PrBody`.
/// - Non-fork PR or `is_trusted_runner(pr_author, policy)`.
/// - `issue >= 1` and `issue != backlog_issue`.
/// - `trace_id` is 32 lowercase hex chars matching `compute_issue_trace_id(repo, issue)`.
/// - `claimed_at` is a UTC RFC 3339 timestamp (`Z` / `+00:00`).
/// - Single unambiguous cardinality (conflicting `fabrica:trace` markers reject with
///   `DuplicateMarker`).
/// - Cross-checked against authoritative single-issue closing references (`Closes #<m>`).
pub fn verify_trace_anchor(
    body: &str,
    ctx: &TraceVerificationContext<'_>,
    policy: &TrustedActorPolicy,
) -> TraceVerificationResult {
    let extracted = extract_markers(body, MarkerSurface::PrBody);
    let mut rejections = Vec::new();
    let mut trace_markers = Vec::new();

    for rejection in extracted.rejections {
        if rejection.marker_kind == "trace" || rejection.marker_kind == "unknown" {
            rejections.push(rejection);
        }
    }

    for marker in extracted.markers {
        if marker.known_kind == KnownMarkerKind::Trace {
            trace_markers.push(marker);
        }
    }

    let (verified_pair, trace_rejections) =
        verify_trace_marker_list(body, trace_markers, ctx, policy);
    rejections.extend(trace_rejections);

    TraceVerificationResult {
        anchor: verified_pair.map(|(_, anchor)| anchor),
        rejections,
    }
}

/// Validates strict 0-or-1 pairing of `fabrica:backlog:start` and `fabrica:backlog:end`
/// delimiters extracted from `MarkerSurface::BacklogBody` (ADR 0016 Sections 3 & 4).
pub fn verify_backlog_delimiters(
    extraction: &MarkerExtractionResult,
) -> Result<Option<(ByteSpan, ByteSpan)>, MarkerRejection> {
    verify_backlog_delimiter_slice(&extraction.markers)
}

fn verify_backlog_delimiter_slice(
    markers: &[ParsedMarker],
) -> Result<Option<(ByteSpan, ByteSpan)>, MarkerRejection> {
    let mut starts = Vec::new();
    let mut ends = Vec::new();

    for marker in markers {
        if marker.known_kind == KnownMarkerKind::Backlog {
            match marker.delimiter_boundary() {
                Some(DelimiterBoundary::Start) => starts.push(marker.span),
                Some(DelimiterBoundary::End) => ends.push(marker.span),
                None => {}
            }
        }
    }

    match (starts.as_slice(), ends.as_slice()) {
        ([], []) => Ok(None),
        ([start], [end]) if start.start < end.start => Ok(Some((*start, *end))),
        ([start], [end]) => Err(MarkerRejection {
            marker_kind: "backlog".to_string(),
            trust_tier: TrustTier::Structural,
            surface: MarkerSurface::BacklogBody,
            reason_code: MarkerRejectionReason::MalformedSyntax,
            details: "fabrica:backlog:end appears before fabrica:backlog:start".to_string(),
            span: if end.start < start.start {
                *end
            } else {
                *start
            },
        }),
        ([start, second, ..], _) => Err(MarkerRejection {
            marker_kind: "backlog".to_string(),
            trust_tier: TrustTier::Structural,
            surface: MarkerSurface::BacklogBody,
            reason_code: MarkerRejectionReason::DuplicateMarker,
            details: format!(
                "duplicate fabrica:backlog:start delimiter (first at line {})",
                start.line_number
            ),
            span: *second,
        }),
        (_, [end, second, ..]) => Err(MarkerRejection {
            marker_kind: "backlog".to_string(),
            trust_tier: TrustTier::Structural,
            surface: MarkerSurface::BacklogBody,
            reason_code: MarkerRejectionReason::DuplicateMarker,
            details: format!(
                "duplicate fabrica:backlog:end delimiter (first at line {})",
                end.line_number
            ),
            span: *second,
        }),
        ([start], []) => Err(MarkerRejection {
            marker_kind: "backlog".to_string(),
            trust_tier: TrustTier::Structural,
            surface: MarkerSurface::BacklogBody,
            reason_code: MarkerRejectionReason::MalformedSyntax,
            details: "unmatched fabrica:backlog:start delimiter without closing end".to_string(),
            span: *start,
        }),
        ([], [end]) => Err(MarkerRejection {
            marker_kind: "backlog".to_string(),
            trust_tier: TrustTier::Structural,
            surface: MarkerSurface::BacklogBody,
            reason_code: MarkerRejectionReason::MalformedSyntax,
            details: "unmatched fabrica:backlog:end delimiter without opening start".to_string(),
            span: *end,
        }),
    }
}

fn rejection_for(
    marker: &ParsedMarker,
    reason_code: MarkerRejectionReason,
    details: impl Into<String>,
) -> MarkerRejection {
    MarkerRejection {
        marker_kind: marker.kind.clone(),
        trust_tier: marker.trust_tier,
        surface: marker.surface,
        reason_code,
        details: details.into(),
        span: marker.span,
    }
}

fn verify_suggestion_marker(
    body: &str,
    marker: &ParsedMarker,
    ctx: &MarkerVerificationContext<'_>,
    policy: &TrustedActorPolicy,
) -> Result<(), MarkerRejection> {
    let mismatch = |details| rejection_for(marker, MarkerRejectionReason::ScopeMismatch, details);
    let (Some(author), Some(head), Some(thread)) =
        (ctx.pr_author, ctx.pr_head_sha, ctx.review_thread)
    else {
        return Err(mismatch("missing live PR or thread scope"));
    };
    if author.trim().is_empty()
        || policy.self_login().is_empty()
        || !is_trusted_peer_agent(
            ctx.actor,
            author,
            policy.self_login(),
            policy.trusted_logins(),
        )
    {
        return Err(rejection_for(
            marker,
            MarkerRejectionReason::UntrustedAuthor,
            "suggestion requires an explicitly allowlisted peer",
        ));
    }
    let field = |key| {
        marker.field(key).ok_or_else(|| {
            rejection_for(
                marker,
                MarkerRejectionReason::MissingRequiredField,
                format!("fabrica:suggestion missing '{key}'"),
            )
        })
    };
    let marked_head = field("head")?;
    if !is_valid_sha40(marked_head)
        || !marked_head.eq_ignore_ascii_case(head)
        || ctx
            .comment_commit_id
            .is_some_and(|commit| !commit.eq_ignore_ascii_case(head))
    {
        return Err(mismatch(
            "suggestion or comment commit does not match PR head",
        ));
    }
    let start = parse_positive_u32(field("start")?);
    let end = parse_positive_u32(field("end")?);
    if !matches!((start, end), (Some(a), Some(b)) if a <= b && b - a < 25)
        || start != thread.start_line.or(thread.line)
        || end != thread.line
        || field("side")? != "RIGHT"
        || thread.diff_side != Some(DiffSide::Right)
        || thread.start_diff_side == Some(DiffSide::Left)
        || thread.is_outdated
    {
        return Err(mismatch(
            "suggestion does not match the current RIGHT range",
        ));
    }
    let hash = field("sha256")?;
    let blocks = extract_github_suggestion_blocks(body);
    let [block] = blocks.as_slice() else {
        return Err(mismatch("expected exactly one suggestion block"));
    };
    let next_line = body[marker.span.end..]
        .lines()
        .take_while(|line| line.trim().is_empty())
        .count()
        + marker.span.line_number
        + 1;
    if block.start_line != next_line
        || !block.is_bounded_replacement()
        || hash != &sha256_hex(block.code.as_bytes())[..16]
    {
        return Err(mismatch(
            "suggestion payload is misplaced, invalid or has a different hash",
        ));
    }
    Ok(())
}

fn verify_tier1_actor(
    marker: &ParsedMarker,
    actor: &MarkerActor,
    policy: &TrustedActorPolicy,
) -> Result<(), MarkerRejection> {
    policy.verify_trusted_runner(actor).map_err(|reason_code| {
        rejection_for(
            marker,
            reason_code,
            format!(
                "actor failed {} verification for marker '{}'",
                marker.trust_tier, marker.kind
            ),
        )
    })
}

pub(crate) fn verify_attempt_marker(
    marker: &ParsedMarker,
    ctx: &MarkerVerificationContext<'_>,
    policy: &TrustedActorPolicy,
) -> Result<bool, MarkerRejection> {
    verify_tier1_actor(marker, ctx.actor, policy)?;

    let attempt_type = marker.field("type").ok_or_else(|| {
        rejection_for(
            marker,
            MarkerRejectionReason::MissingRequiredField,
            "fabrica:attempt missing required 'type' field",
        )
    })?;
    if !is_valid_snake_slug(attempt_type) {
        return Err(rejection_for(
            marker,
            MarkerRejectionReason::MissingRequiredField,
            "fabrica:attempt 'type' must be a valid snake_case identifier",
        ));
    }

    let raw_count = marker.field("count").ok_or_else(|| {
        rejection_for(
            marker,
            MarkerRejectionReason::MissingRequiredField,
            "fabrica:attempt missing required 'count' field",
        )
    })?;
    if parse_positive_u32(raw_count).is_none() {
        return Err(rejection_for(
            marker,
            MarkerRejectionReason::MissingRequiredField,
            "fabrica:attempt 'count' must be a positive 32-bit integer >= 1",
        ));
    }

    let head = marker.field("head").ok_or_else(|| {
        rejection_for(
            marker,
            MarkerRejectionReason::MissingRequiredField,
            "fabrica:attempt missing required 'head' field",
        )
    })?;
    if !is_valid_sha40(head) {
        return Err(rejection_for(
            marker,
            MarkerRejectionReason::MissingRequiredField,
            "fabrica:attempt 'head' must be 40 lowercase hex characters",
        ));
    }

    if let Some(from) = marker.field("from")
        && !is_valid_sha40(from)
    {
        return Err(rejection_for(
            marker,
            MarkerRejectionReason::MissingRequiredField,
            "fabrica:attempt 'from' must be 40 lowercase hex characters",
        ));
    }
    if let Some(at) = marker.field("at")
        && parse_utc_rfc3339(at).is_none()
    {
        return Err(rejection_for(
            marker,
            MarkerRejectionReason::MissingRequiredField,
            "fabrica:attempt 'at' must be a valid UTC RFC 3339 timestamp",
        ));
    }
    if let Some(credits) = marker.field("credits") {
        let valid_credits = credits
            .parse::<f64>()
            .is_ok_and(|v| v.is_finite() && v >= 0.0);
        if !valid_credits {
            return Err(rejection_for(
                marker,
                MarkerRejectionReason::MissingRequiredField,
                "fabrica:attempt 'credits' must be a finite non-negative number",
            ));
        }
    }

    // ADR 0016 Section 1 forward compatibility: ignore unrecognized extensible `type=` slugs.
    let is_review_failure = match attempt_type {
        "ci_fix" | "sync" | "feedback" => false,
        "review_failure" => true,
        _ => return Ok(false),
    };

    let pr_author = ctx
        .pr_author
        .map(normalize_login)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            rejection_for(
                marker,
                MarkerRejectionReason::ScopeMismatch,
                "missing PR author context for fabrica:attempt verification",
            )
        })?;
    let actor_login = normalize_login(&ctx.actor.login);

    if is_review_failure {
        if actor_login == pr_author {
            return Err(rejection_for(
                marker,
                MarkerRejectionReason::UntrustedAuthor,
                "fabrica:attempt type=review_failure must be authored by a peer runner, not pr.author",
            ));
        }
        let Some(pr_head) = ctx.pr_head_sha else {
            return Err(rejection_for(
                marker,
                MarkerRejectionReason::ScopeMismatch,
                "missing PR head SHA context for fabrica:attempt type=review_failure",
            ));
        };
        if !head.eq_ignore_ascii_case(pr_head) {
            return Err(rejection_for(
                marker,
                MarkerRejectionReason::ScopeMismatch,
                "fabrica:attempt type=review_failure 'head' does not match current PR head SHA",
            ));
        }
    } else if actor_login != pr_author {
        return Err(rejection_for(
            marker,
            MarkerRejectionReason::UntrustedAuthor,
            format!("fabrica:attempt type={attempt_type} must be authored by pr.author"),
        ));
    }

    if let Some(reset_at) = ctx.needs_human_reset_at {
        let Some(created_at) = ctx.comment_created_at else {
            return Err(rejection_for(
                marker,
                MarkerRejectionReason::ScopeMismatch,
                "missing comment timestamp for needs-human reset window verification",
            ));
        };
        if created_at <= reset_at {
            return Err(rejection_for(
                marker,
                MarkerRejectionReason::ScopeMismatch,
                "fabrica:attempt predates latest authorized needs-human reset window",
            ));
        }
    }

    Ok(true)
}

fn verify_review_claim_marker(
    marker: &ParsedMarker,
    ctx: &MarkerVerificationContext<'_>,
    policy: &TrustedActorPolicy,
) -> Result<(), MarkerRejection> {
    verify_review_claim_scope(marker, ctx, policy)?;
    verify_review_claim_freshness(marker, ctx)
}

pub(crate) fn verify_review_claim_scope(
    marker: &ParsedMarker,
    ctx: &MarkerVerificationContext<'_>,
    policy: &TrustedActorPolicy,
) -> Result<(), MarkerRejection> {
    verify_tier1_actor(marker, ctx.actor, policy)?;

    let agent = marker.field("agent").ok_or_else(|| {
        rejection_for(
            marker,
            MarkerRejectionReason::MissingRequiredField,
            "fabrica:review-claim missing required 'agent' field",
        )
    })?;
    let sha = marker.field("sha").ok_or_else(|| {
        rejection_for(
            marker,
            MarkerRejectionReason::MissingRequiredField,
            "fabrica:review-claim missing required 'sha' field",
        )
    })?;
    if !is_valid_sha40(sha) {
        return Err(rejection_for(
            marker,
            MarkerRejectionReason::MissingRequiredField,
            "fabrica:review-claim 'sha' must be 40 lowercase hex characters",
        ));
    }
    let state = marker.field("state").ok_or_else(|| {
        rejection_for(
            marker,
            MarkerRejectionReason::MissingRequiredField,
            "fabrica:review-claim missing required 'state' field",
        )
    })?;
    if !matches!(state, "claimed" | "released") {
        return Err(rejection_for(
            marker,
            MarkerRejectionReason::MissingRequiredField,
            "fabrica:review-claim 'state' must be 'claimed' or 'released'",
        ));
    }

    let actor_login = normalize_login(&ctx.actor.login);
    if actor_login != normalize_login(agent) {
        return Err(rejection_for(
            marker,
            MarkerRejectionReason::UntrustedAuthor,
            "fabrica:review-claim 'agent' does not match comment author",
        ));
    }

    let pr_author = ctx
        .pr_author
        .map(normalize_login)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            rejection_for(
                marker,
                MarkerRejectionReason::ScopeMismatch,
                "missing PR author context for fabrica:review-claim verification",
            )
        })?;
    if actor_login == pr_author {
        return Err(rejection_for(
            marker,
            MarkerRejectionReason::UntrustedAuthor,
            "fabrica:review-claim author must not equal pr.author",
        ));
    }

    let Some(pr_head) = ctx.pr_head_sha else {
        return Err(rejection_for(
            marker,
            MarkerRejectionReason::ScopeMismatch,
            "missing PR head SHA context for fabrica:review-claim verification",
        ));
    };
    if !sha.eq_ignore_ascii_case(pr_head) {
        return Err(rejection_for(
            marker,
            MarkerRejectionReason::ScopeMismatch,
            "fabrica:review-claim 'sha' does not match current PR head SHA",
        ));
    }

    Ok(())
}

pub(crate) fn review_claim_expired(
    created_at: DateTime<Utc>,
    now: DateTime<Utc>,
    timeout_secs: u64,
) -> bool {
    now.signed_duration_since(created_at).num_seconds()
        >= i64::try_from(timeout_secs).unwrap_or(i64::MAX)
}

pub(crate) fn verify_review_claim_freshness(
    marker: &ParsedMarker,
    ctx: &MarkerVerificationContext<'_>,
) -> Result<(), MarkerRejection> {
    if marker.field("state") == Some("claimed") {
        let (Some(created_at), Some(now), Some(timeout_secs)) = (
            ctx.comment_created_at,
            ctx.now,
            ctx.review_claim_timeout_seconds,
        ) else {
            return Err(rejection_for(
                marker,
                MarkerRejectionReason::ScopeMismatch,
                "missing freshness window context for active fabrica:review-claim",
            ));
        };
        if review_claim_expired(created_at, now, timeout_secs) {
            return Err(rejection_for(
                marker,
                MarkerRejectionReason::ScopeMismatch,
                "fabrica:review-claim has expired beyond review_claim_timeout_seconds",
            ));
        }
    }

    Ok(())
}

fn verify_test_validity_marker(
    body: &str,
    marker: &ParsedMarker,
    ctx: &MarkerVerificationContext<'_>,
    policy: &TrustedActorPolicy,
) -> Result<(), MarkerRejection> {
    let Some(is_fork) = ctx.is_fork else {
        return Err(rejection_for(
            marker,
            MarkerRejectionReason::ScopeMismatch,
            "missing fork provenance context for fabrica:test-validity verification",
        ));
    };
    if is_fork {
        return Err(rejection_for(
            marker,
            MarkerRejectionReason::UntrustedAuthor,
            "fabrica:test-validity is not trusted on fork PRs",
        ));
    }
    verify_tier1_actor(marker, ctx.actor, policy)?;

    let base = marker.field("base").ok_or_else(|| {
        rejection_for(
            marker,
            MarkerRejectionReason::MissingRequiredField,
            "fabrica:test-validity missing required 'base' field",
        )
    })?;
    if !is_valid_sha40(base) {
        return Err(rejection_for(
            marker,
            MarkerRejectionReason::MissingRequiredField,
            "fabrica:test-validity 'base' must be 40 lowercase hex characters",
        ));
    }

    let head = marker.field("head").ok_or_else(|| {
        rejection_for(
            marker,
            MarkerRejectionReason::MissingRequiredField,
            "fabrica:test-validity missing required 'head' field",
        )
    })?;
    if !is_valid_sha40(head) {
        return Err(rejection_for(
            marker,
            MarkerRejectionReason::MissingRequiredField,
            "fabrica:test-validity 'head' must be 40 lowercase hex characters",
        ));
    }

    for field in ["class", "mode", "verdict"] {
        let val = marker.field(field).ok_or_else(|| {
            rejection_for(
                marker,
                MarkerRejectionReason::MissingRequiredField,
                format!("fabrica:test-validity missing required '{field}' field"),
            )
        })?;
        if !is_valid_snake_slug(val) {
            return Err(rejection_for(
                marker,
                MarkerRejectionReason::MissingRequiredField,
                format!("fabrica:test-validity '{field}' must be a valid snake_case identifier"),
            ));
        }
    }

    if !is_in_validation_section(body, marker.span) {
        return Err(rejection_for(
            marker,
            MarkerRejectionReason::ScopeMismatch,
            "fabrica:test-validity must appear inside the PR body '## Validation' section",
        ));
    }

    let Some(expected_head) = ctx.pr_head_sha else {
        return Err(rejection_for(
            marker,
            MarkerRejectionReason::ScopeMismatch,
            "missing PR head SHA context for fabrica:test-validity verification",
        ));
    };
    let Some(expected_base) = ctx.effective_base_sha else {
        return Err(rejection_for(
            marker,
            MarkerRejectionReason::ScopeMismatch,
            "missing effective base SHA context for fabrica:test-validity verification",
        ));
    };
    if !head.eq_ignore_ascii_case(expected_head) || !base.eq_ignore_ascii_case(expected_base) {
        return Err(rejection_for(
            marker,
            MarkerRejectionReason::ScopeMismatch,
            "fabrica:test-validity base/head SHAs do not match current PR commit bindings",
        ));
    }

    Ok(())
}

fn verify_decomposition_marker(
    marker: &ParsedMarker,
    ctx: &MarkerVerificationContext<'_>,
    policy: &TrustedActorPolicy,
) -> Result<(), MarkerRejection> {
    verify_tier1_actor(marker, ctx.actor, policy)?;

    let id = marker.field("id").ok_or_else(|| {
        rejection_for(
            marker,
            MarkerRejectionReason::MissingRequiredField,
            "fabrica:decomposition missing required 'id' field",
        )
    })?;
    let hash = marker.field("hash").ok_or_else(|| {
        rejection_for(
            marker,
            MarkerRejectionReason::MissingRequiredField,
            "fabrica:decomposition missing required 'hash' field",
        )
    })?;
    if !is_valid_lower_hex(hash, 12) {
        return Err(rejection_for(
            marker,
            MarkerRejectionReason::MissingRequiredField,
            "fabrica:decomposition 'hash' must be 12 lowercase hex characters",
        ));
    }
    if !matches!(
        marker.field("trigger"),
        Some("stage2_too_complex" | "manual_label" | "proactive_grooming")
    ) || marker.field("state") != Some("proposed")
    {
        return Err(rejection_for(
            marker,
            MarkerRejectionReason::MissingRequiredField,
            "fabrica:decomposition requires a valid trigger and state=proposed",
        ));
    }
    let raw_depth = marker.field("depth").ok_or_else(|| {
        rejection_for(
            marker,
            MarkerRejectionReason::MissingRequiredField,
            "fabrica:decomposition missing required 'depth' field",
        )
    })?;
    if parse_positive_u64(raw_depth).is_none() {
        return Err(rejection_for(
            marker,
            MarkerRejectionReason::MissingRequiredField,
            "fabrica:decomposition 'depth' must be a positive integer >= 1",
        ));
    }

    let Some(parent) = ctx.entity_number else {
        return Err(rejection_for(
            marker,
            MarkerRejectionReason::ScopeMismatch,
            "missing parent issue number for fabrica:decomposition verification",
        ));
    };
    if proposal_parent(id) != Some(parent) {
        return Err(rejection_for(
            marker,
            MarkerRejectionReason::ScopeMismatch,
            format!("fabrica:decomposition 'id' must match dec-{parent}-<8-hex>"),
        ));
    }

    Ok(())
}

fn verify_decomposition_declined_marker(
    marker: &ParsedMarker,
    ctx: &MarkerVerificationContext<'_>,
    policy: &TrustedActorPolicy,
) -> Result<(), MarkerRejection> {
    verify_tier1_actor(marker, ctx.actor, policy)?;

    let proposal = marker.field("proposal").ok_or_else(|| {
        rejection_for(
            marker,
            MarkerRejectionReason::MissingRequiredField,
            "fabrica:decomposition-declined missing required 'proposal' field",
        )
    })?;
    for hash_field in ["issue_hash", "adr_hash"] {
        let val = marker.field(hash_field).ok_or_else(|| {
            rejection_for(
                marker,
                MarkerRejectionReason::MissingRequiredField,
                format!("fabrica:decomposition-declined missing required '{hash_field}' field"),
            )
        })?;
        if !is_valid_lower_hex(val, 12) {
            return Err(rejection_for(
                marker,
                MarkerRejectionReason::MissingRequiredField,
                format!(
                    "fabrica:decomposition-declined '{hash_field}' must be 12 lowercase hex characters"
                ),
            ));
        }
    }
    if !marker
        .field("by")
        .is_some_and(|login| is_valid_github_login(login) && !is_bot_login(login))
    {
        return Err(rejection_for(
            marker,
            MarkerRejectionReason::MissingRequiredField,
            "fabrica:decomposition-declined requires a human login in 'by'",
        ));
    }
    let raw_at = marker.field("at").ok_or_else(|| {
        rejection_for(
            marker,
            MarkerRejectionReason::MissingRequiredField,
            "fabrica:decomposition-declined missing required 'at' field",
        )
    })?;
    if parse_utc_rfc3339(raw_at).is_none() {
        return Err(rejection_for(
            marker,
            MarkerRejectionReason::MissingRequiredField,
            "fabrica:decomposition-declined 'at' must be a valid UTC RFC 3339 timestamp",
        ));
    }

    let Some(parent) = ctx.entity_number else {
        return Err(rejection_for(
            marker,
            MarkerRejectionReason::ScopeMismatch,
            "missing parent issue number for fabrica:decomposition-declined verification",
        ));
    };
    if proposal_parent(proposal) != Some(parent) {
        return Err(rejection_for(
            marker,
            MarkerRejectionReason::ScopeMismatch,
            format!("fabrica:decomposition-declined 'proposal' must match dec-{parent}-<8-hex>"),
        ));
    }
    let Some(trusted_ids) = ctx.trusted_proposal_ids else {
        return Err(rejection_for(
            marker,
            MarkerRejectionReason::ScopeMismatch,
            "missing trusted proposal IDs evidence for fabrica:decomposition-declined verification",
        ));
    };
    if !trusted_ids.iter().any(|known| known == proposal) {
        return Err(rejection_for(
            marker,
            MarkerRejectionReason::ScopeMismatch,
            "fabrica:decomposition-declined 'proposal' does not match a trusted proposal on this issue",
        ));
    }

    Ok(())
}

fn verify_lineage_marker(
    marker: &ParsedMarker,
    ctx: &MarkerVerificationContext<'_>,
    policy: &TrustedActorPolicy,
) -> Result<(), MarkerRejection> {
    verify_tier1_actor(marker, ctx.actor, policy)?;

    let raw_parent = marker.field("parent").ok_or_else(|| {
        rejection_for(
            marker,
            MarkerRejectionReason::MissingRequiredField,
            "fabrica:lineage missing required 'parent' field",
        )
    })?;
    let parent_num = parse_local_issue_ref(raw_parent).ok_or_else(|| {
        rejection_for(
            marker,
            MarkerRejectionReason::MissingRequiredField,
            "fabrica:lineage 'parent' must be a positive local issue reference (#<n>)",
        )
    })?;

    let raw_root = marker.field("root").ok_or_else(|| {
        rejection_for(
            marker,
            MarkerRejectionReason::MissingRequiredField,
            "fabrica:lineage missing required 'root' field",
        )
    })?;
    let Some(root) = parse_local_issue_ref(raw_root) else {
        return Err(rejection_for(
            marker,
            MarkerRejectionReason::MissingRequiredField,
            "fabrica:lineage 'root' must be a positive local issue reference (#<n>)",
        ));
    };

    let raw_depth = marker.field("depth").ok_or_else(|| {
        rejection_for(
            marker,
            MarkerRejectionReason::MissingRequiredField,
            "fabrica:lineage missing required 'depth' field",
        )
    })?;
    if parse_positive_u64(raw_depth).is_none() {
        return Err(rejection_for(
            marker,
            MarkerRejectionReason::MissingRequiredField,
            "fabrica:lineage 'depth' must be a positive integer >= 1",
        ));
    }

    let Some(issue_num) = ctx.entity_number else {
        return Err(rejection_for(
            marker,
            MarkerRejectionReason::ScopeMismatch,
            "missing issue number context for fabrica:lineage self-loop check",
        ));
    };
    if parent_num == issue_num || root == issue_num {
        return Err(rejection_for(
            marker,
            MarkerRejectionReason::ScopeMismatch,
            "fabrica:lineage 'parent' and 'root' must not reference the child issue itself",
        ));
    }

    Ok(())
}

/// Canonical ADR 0015 footer, including the companion operation key.
pub fn format_finding_markers(
    fp: &str,
    category: &str,
    severity: crate::config::SecuritySeverity,
) -> Result<String, MarkerFormatError> {
    for (key, value, valid) in [
        ("fp", fp, is_valid_lower_hex(fp, 16)),
        ("category", category, is_valid_snake_slug(category)),
    ] {
        if !valid {
            return Err(MarkerFormatError::InvalidValue {
                key: key.into(),
                value: value.into(),
            });
        }
    }
    let finding = format_kv_marker(
        "security-finding",
        CANONICAL_MARKER_VERSION,
        &[
            ("fp", fp),
            ("category", category),
            ("severity", severity.as_str()),
            ("workflow", crate::topology::SECURITY_REVIEW_WORKFLOW),
        ],
    )?;
    let operation = format_kv_marker(
        "idempotency",
        CANONICAL_MARKER_VERSION,
        &[("key", &format!("security-finding:{fp}"))],
    )?;
    Ok(format!("{finding}\n{operation}"))
}

/// Supply a runner-derived fingerprint, not a value read from `body`.
pub fn verify_finding_markers(
    body: &str,
    surface: MarkerSurface,
    ctx: MarkerVerificationContext<'_>,
    policy: &TrustedActorPolicy,
    expected_fp: &str,
) -> MarkerExtractionResult {
    let key = format!("security-finding:{expected_fp}");
    let ctx = ctx
        .with_expected_finding_fp(expected_fp)
        .with_expected_idempotency_key(&key);
    let mut result = extract_verified_markers(body, surface, &ctx, policy);
    result.markers.retain(|marker| {
        matches!(
            marker.known_kind,
            KnownMarkerKind::SecurityFinding | KnownMarkerKind::Idempotency
        )
    });
    result
}

fn verify_security_finding_marker(
    marker: &ParsedMarker,
    ctx: &MarkerVerificationContext<'_>,
    policy: &TrustedActorPolicy,
) -> Result<(), MarkerRejection> {
    // On SecurityAdvisory, GitHub enforces maintainer / repository_advisories:write ACL server-side.
    if marker.surface != MarkerSurface::SecurityAdvisory
        && !policy.is_trusted_runner(ctx.actor)
        && !policy.is_authorized_human(ctx.actor)
    {
        return Err(rejection_for(
            marker,
            MarkerRejectionReason::UntrustedAuthor,
            "fabrica:security-finding on an issue requires a trusted runner or authorized human",
        ));
    }

    let fp = marker.field("fp").ok_or_else(|| {
        rejection_for(
            marker,
            MarkerRejectionReason::MissingRequiredField,
            "fabrica:security-finding missing required 'fp' field",
        )
    })?;
    if !is_valid_lower_hex(fp, 16) {
        return Err(rejection_for(
            marker,
            MarkerRejectionReason::MissingRequiredField,
            "fabrica:security-finding 'fp' must be 16 lowercase hex characters",
        ));
    }

    for field in ["category", "workflow"] {
        let val = marker.field(field).ok_or_else(|| {
            rejection_for(
                marker,
                MarkerRejectionReason::MissingRequiredField,
                format!("fabrica:security-finding missing required '{field}' field"),
            )
        })?;
        if !is_valid_snake_slug(val) {
            return Err(rejection_for(
                marker,
                MarkerRejectionReason::MissingRequiredField,
                format!("fabrica:security-finding '{field}' must be a valid snake_case identifier"),
            ));
        }
    }

    if marker.field("workflow") != Some(crate::topology::SECURITY_REVIEW_WORKFLOW) {
        return Err(rejection_for(
            marker,
            MarkerRejectionReason::ScopeMismatch,
            "fabrica:security-finding workflow does not match security_review",
        ));
    }
    let severity = marker.field("severity").ok_or_else(|| {
        rejection_for(
            marker,
            MarkerRejectionReason::MissingRequiredField,
            "fabrica:security-finding missing required 'severity' field",
        )
    })?;
    if !matches!(severity, "critical" | "high" | "medium" | "low") {
        return Err(rejection_for(
            marker,
            MarkerRejectionReason::MissingRequiredField,
            "fabrica:security-finding 'severity' must be critical, high, medium, or low",
        ));
    }

    let Some(expected_fp) = ctx.expected_finding_fp else {
        return Err(rejection_for(
            marker,
            MarkerRejectionReason::ScopeMismatch,
            "missing expected finding fingerprint for fabrica:security-finding verification",
        ));
    };
    if !fp.eq_ignore_ascii_case(expected_fp) {
        return Err(rejection_for(
            marker,
            MarkerRejectionReason::ScopeMismatch,
            "fabrica:security-finding 'fp' does not match expected finding fingerprint",
        ));
    }

    Ok(())
}

fn verify_human_command_marker(
    marker: &ParsedMarker,
    ctx: &MarkerVerificationContext<'_>,
    policy: &TrustedActorPolicy,
) -> Result<(), MarkerRejection> {
    if let Err(reason_code) = policy.verify_authorized_human(ctx.actor) {
        let details = match reason_code {
            MarkerRejectionReason::BotNotAllowed => {
                "bot or configured agent login is not permitted for Tier 2 human markers"
                    .to_string()
            }
            _ => format!(
                "actor failed {} verification for marker '{}'",
                marker.trust_tier, marker.kind
            ),
        };
        return Err(rejection_for(marker, reason_code, details));
    }

    let proposal = marker.field("proposal");
    let head = marker.field("head");
    let id = marker.field("id");
    if proposal.is_none() && head.is_none() && id.is_none() {
        return Err(rejection_for(
            marker,
            MarkerRejectionReason::MissingRequiredField,
            "Tier 2 human marker requires a target binding ('proposal', 'head', or 'id')",
        ));
    }
    if let Some(sha) = head
        && !is_valid_sha40(sha)
    {
        return Err(rejection_for(
            marker,
            MarkerRejectionReason::MissingRequiredField,
            "Tier 2 human marker 'head' must be 40 lowercase hex characters",
        ));
    }

    if let Some(prop) = proposal {
        if prop.starts_with("dec-") {
            let Some(entity_num) = ctx.entity_number else {
                return Err(rejection_for(
                    marker,
                    MarkerRejectionReason::ScopeMismatch,
                    "missing entity number for Tier 2 decomposition proposal marker",
                ));
            };
            let expected_prefix = format!("dec-{entity_num}-");
            if prop
                .strip_prefix(&expected_prefix)
                .is_none_or(str::is_empty)
            {
                return Err(rejection_for(
                    marker,
                    MarkerRejectionReason::ScopeMismatch,
                    format!("Tier 2 human marker 'proposal' must carry prefix '{expected_prefix}'"),
                ));
            }
        }

        let has_trusted_list = ctx.trusted_proposal_ids.is_some();
        let matches_expected = ctx.expected_target_binding == Some(prop);
        if !has_trusted_list && !matches_expected {
            return Err(rejection_for(
                marker,
                MarkerRejectionReason::ScopeMismatch,
                "missing or mismatched active proposal evidence for Tier 2 human marker",
            ));
        }
        if let Some(trusted_ids) = ctx.trusted_proposal_ids
            && !trusted_ids.iter().any(|known| known == prop)
        {
            return Err(rejection_for(
                marker,
                MarkerRejectionReason::ScopeMismatch,
                "Tier 2 human marker 'proposal' does not match an active proposal on this entity",
            ));
        }

        let (Some(proposal_at), Some(comment_at)) =
            (ctx.proposal_created_at, ctx.comment_created_at)
        else {
            return Err(rejection_for(
                marker,
                MarkerRejectionReason::ScopeMismatch,
                "missing proposal or comment timestamp to verify Tier 2 human marker post-dates proposal",
            ));
        };
        if comment_at <= proposal_at {
            return Err(rejection_for(
                marker,
                MarkerRejectionReason::ScopeMismatch,
                "Tier 2 human marker must strictly post-date the referenced proposal",
            ));
        }
    }

    if let Some(sha) = head {
        let has_pr_head = ctx.pr_head_sha.is_some();
        let matches_expected = ctx
            .expected_target_binding
            .is_some_and(|expected| sha.eq_ignore_ascii_case(expected));
        if !has_pr_head && !matches_expected {
            return Err(rejection_for(
                marker,
                MarkerRejectionReason::ScopeMismatch,
                "missing or mismatched active head SHA evidence for Tier 2 human marker",
            ));
        }
        if let Some(pr_head) = ctx.pr_head_sha
            && !sha.eq_ignore_ascii_case(pr_head)
        {
            return Err(rejection_for(
                marker,
                MarkerRejectionReason::ScopeMismatch,
                "Tier 2 human marker 'head' does not match active PR head SHA",
            ));
        }
    }

    if let Some(target_id) = id {
        let Some(expected) = ctx.expected_target_binding else {
            return Err(rejection_for(
                marker,
                MarkerRejectionReason::ScopeMismatch,
                "missing active target binding evidence for Tier 2 human marker",
            ));
        };
        if target_id != expected {
            return Err(rejection_for(
                marker,
                MarkerRejectionReason::ScopeMismatch,
                "Tier 2 human marker 'id' does not match active target",
            ));
        }
    }

    if let Some(expected) = ctx.expected_target_binding {
        let matches_target = proposal.is_some_and(|p| p == expected)
            || id.is_some_and(|v| v == expected)
            || head.is_some_and(|h| h.eq_ignore_ascii_case(expected));
        if !matches_target {
            return Err(rejection_for(
                marker,
                MarkerRejectionReason::ScopeMismatch,
                "Tier 2 human marker target binding does not match active target",
            ));
        }
    }

    if proposal.is_none()
        && let Some(proposal_at) = ctx.proposal_created_at
    {
        let Some(comment_at) = ctx.comment_created_at else {
            return Err(rejection_for(
                marker,
                MarkerRejectionReason::ScopeMismatch,
                "missing comment timestamp to verify Tier 2 human marker post-dates referenced target",
            ));
        };
        if comment_at <= proposal_at {
            return Err(rejection_for(
                marker,
                MarkerRejectionReason::ScopeMismatch,
                "Tier 2 human marker must strictly post-date the referenced target",
            ));
        }
    }

    Ok(())
}

fn verify_idempotency_marker(
    body: &str,
    marker: &ParsedMarker,
    verified_companions: &[ParsedMarker],
    ctx: &MarkerVerificationContext<'_>,
    policy: &TrustedActorPolicy,
) -> Result<(), MarkerRejection> {
    verify_tier1_actor(marker, ctx.actor, policy)?;

    let key = marker.field("key").ok_or_else(|| {
        rejection_for(
            marker,
            MarkerRejectionReason::MissingRequiredField,
            "fabrica:idempotency missing required 'key' field",
        )
    })?;
    let Some((namespace, tokens)) = key.split_once(':') else {
        return Err(rejection_for(
            marker,
            MarkerRejectionReason::MissingRequiredField,
            "fabrica:idempotency 'key' must use '<namespace>:<tokens>' format",
        ));
    };
    if namespace.is_empty() || tokens.is_empty() {
        return Err(rejection_for(
            marker,
            MarkerRejectionReason::MissingRequiredField,
            "fabrica:idempotency 'key' namespace and tokens must be non-empty",
        ));
    }

    let Some(expected_key) = ctx.expected_idempotency_key else {
        return Err(rejection_for(
            marker,
            MarkerRejectionReason::ScopeMismatch,
            "missing expected operation key for fabrica:idempotency verification",
        ));
    };
    if key != expected_key {
        return Err(rejection_for(
            marker,
            MarkerRejectionReason::ScopeMismatch,
            "fabrica:idempotency 'key' does not match expected operation key",
        ));
    }

    // ADR 0016 Section 3 surface and companion-scope checks for decomposition and
    // security-finding keys.
    if namespace == "decompose" {
        let parts: Vec<&str> = tokens.split(':').collect();
        let Some(parent_num) = (parts.len() == 3 && parts.iter().all(|p| !p.is_empty()))
            .then(|| parse_positive_u64(parts[0]))
            .flatten()
        else {
            return Err(rejection_for(
                marker,
                MarkerRejectionReason::MissingRequiredField,
                "decompose idempotency key must have format 'decompose:<parent>:<proposal>:<local_id>'",
            ));
        };
        if marker.surface != MarkerSurface::IssueBody {
            return Err(rejection_for(
                marker,
                MarkerRejectionReason::InvalidSurface,
                "decompose idempotency marker is only permitted on child issue bodies",
            ));
        }
        let expected_parent = format!("#{parent_num}");
        let has_companion = verified_companions.iter().any(|m| {
            m.known_kind == KnownMarkerKind::Lineage
                && m.field("parent") == Some(expected_parent.as_str())
        });
        if !has_companion {
            return Err(rejection_for(
                marker,
                MarkerRejectionReason::ScopeMismatch,
                "decompose idempotency marker requires companion verified fabrica:lineage with matching parent",
            ));
        }
        if let Some(expected_target) = ctx.expected_idempotency_target {
            verify_idempotency_target_binding(marker, expected_target, ctx.entity_number)?;
        }
    } else if namespace == "security-finding" {
        if !is_valid_lower_hex(tokens, 16) {
            return Err(rejection_for(
                marker,
                MarkerRejectionReason::MissingRequiredField,
                "security-finding idempotency key must carry a 16-hex lowercase fingerprint",
            ));
        }
        if !matches!(
            marker.surface,
            MarkerSurface::IssueBody | MarkerSurface::SecurityAdvisory
        ) {
            return Err(rejection_for(
                marker,
                MarkerRejectionReason::InvalidSurface,
                "security-finding idempotency marker is only permitted on issue bodies or security advisories",
            ));
        }
        let has_companion = verified_companions.iter().any(|m| {
            m.known_kind == KnownMarkerKind::SecurityFinding && m.field("fp") == Some(tokens)
        });
        if !has_companion {
            return Err(rejection_for(
                marker,
                MarkerRejectionReason::ScopeMismatch,
                "security-finding idempotency marker requires companion verified fabrica:security-finding with matching fp",
            ));
        }
        if let Some(expected_target) = ctx.expected_idempotency_target {
            verify_idempotency_target_binding(marker, expected_target, ctx.entity_number)?;
        }
    } else {
        // ADR 0007 outbox and any other non-companion idempotency markers require independently
        // supplied target surface + entity metadata and must reside on that exact target entity.
        let Some(expected_target) = ctx.expected_idempotency_target else {
            return Err(rejection_for(
                marker,
                MarkerRejectionReason::ScopeMismatch,
                "missing expected target metadata for fabrica:idempotency verification",
            ));
        };
        verify_idempotency_target_binding(marker, expected_target, ctx.entity_number)?;
        if namespace == "delivery" {
            let checkpoint = delivery::verify(body, marker, ctx)?;
            delivery::verify_scope(marker, &checkpoint, ctx)?;
        }
    }

    Ok(())
}

fn verify_idempotency_target_binding(
    marker: &ParsedMarker,
    expected_target: IdempotencyTarget,
    observed_entity: Option<u64>,
) -> Result<(), MarkerRejection> {
    if marker.surface != expected_target.surface {
        return Err(rejection_for(
            marker,
            MarkerRejectionReason::InvalidSurface,
            format!(
                "fabrica:idempotency marker appeared on surface '{}' but expected '{}'",
                marker.surface, expected_target.surface
            ),
        ));
    }
    if expected_target.entity_number == 0 {
        return Err(rejection_for(
            marker,
            MarkerRejectionReason::ScopeMismatch,
            "expected idempotency target entity_number must be a positive integer >= 1",
        ));
    }
    let Some(observed) = observed_entity else {
        return Err(rejection_for(
            marker,
            MarkerRejectionReason::ScopeMismatch,
            "missing observed entity number for fabrica:idempotency target verification",
        ));
    };
    if observed != expected_target.entity_number {
        return Err(rejection_for(
            marker,
            MarkerRejectionReason::ScopeMismatch,
            format!(
                "fabrica:idempotency marker observed on entity #{observed} does not match expected target #{}",
                expected_target.entity_number
            ),
        ));
    }
    Ok(())
}

fn verify_trace_markers_step5(
    body: &str,
    trace_markers: Vec<ParsedMarker>,
    ctx: &MarkerVerificationContext<'_>,
    policy: &TrustedActorPolicy,
    verified: &mut Vec<ParsedMarker>,
    rejections: &mut Vec<MarkerRejection>,
) {
    let (Some(repo), Some(is_fork)) = (ctx.repo, ctx.is_fork) else {
        for marker in trace_markers {
            rejections.push(rejection_for(
                &marker,
                MarkerRejectionReason::ScopeMismatch,
                "missing repo or fork provenance context for fabrica:trace verification",
            ));
        }
        return;
    };

    let trace_ctx = TraceVerificationContext {
        repo,
        backlog_issue: ctx.backlog_issue,
        closing_issues: ctx.closing_issues,
        is_fork,
        pr_author: ctx.actor,
    };
    let (verified_pair, trace_rejections) =
        verify_trace_marker_list(body, trace_markers, &trace_ctx, policy);
    rejections.extend(trace_rejections);
    if let Some((marker, _)) = verified_pair {
        verified.push(marker);
    }
}

fn verify_trace_marker_list(
    body: &str,
    trace_markers: Vec<ParsedMarker>,
    ctx: &TraceVerificationContext<'_>,
    policy: &TrustedActorPolicy,
) -> (
    Option<(ParsedMarker, VerifiedTraceAnchor)>,
    Vec<MarkerRejection>,
) {
    let mut rejections = Vec::new();
    let mut trace_candidates = Vec::new();

    for marker in trace_markers {
        if ctx.is_fork && !policy.is_trusted_runner(ctx.pr_author) {
            rejections.push(MarkerRejection {
                marker_kind: "trace".to_string(),
                trust_tier: TrustTier::RunnerState,
                surface: MarkerSurface::PrBody,
                reason_code: MarkerRejectionReason::UntrustedAuthor,
                details: "fork PR trace anchor requires a trusted runner author".to_string(),
                span: marker.span,
            });
            continue;
        }

        match parse_and_verify_trace_fields(&marker, ctx) {
            Ok(anchor) => trace_candidates.push((marker, anchor)),
            Err(rejection) => rejections.push(rejection),
        }
    }

    let Some((first_marker, first_anchor)) = trace_candidates.first().cloned() else {
        return (None, rejections);
    };

    let has_conflicting_duplicate = trace_candidates.iter().skip(1).any(|(_, other)| {
        other.issue != first_anchor.issue
            || other.trace_id != first_anchor.trace_id
            || other.claimed_at != first_anchor.claimed_at
    });
    if has_conflicting_duplicate {
        rejections.push(MarkerRejection {
            marker_kind: "trace".to_string(),
            trust_tier: TrustTier::RunnerState,
            surface: MarkerSurface::PrBody,
            reason_code: MarkerRejectionReason::DuplicateMarker,
            details: "multiple conflicting fabrica:trace markers in PR body".to_string(),
            span: first_anchor.span,
        });
        return (None, rejections);
    }

    let closing_issues = ctx.closing_issues.map_or_else(
        || extract_local_closing_issues(body, ctx.repo),
        |issues| issues.iter().copied().collect(),
    );
    if closing_issues.len() == 1
        && let Some(&closing_issue) = closing_issues.first()
        && closing_issue != first_anchor.issue
    {
        rejections.push(MarkerRejection {
            marker_kind: "trace".to_string(),
            trust_tier: TrustTier::RunnerState,
            surface: MarkerSurface::PrBody,
            reason_code: MarkerRejectionReason::ScopeMismatch,
            details: format!(
                "fabrica:trace issue #{0} conflicts with closing reference #{closing_issue}",
                first_anchor.issue
            ),
            span: first_anchor.span,
        });
        return (None, rejections);
    }

    (Some((first_marker, first_anchor)), rejections)
}

fn verify_backlog_markers_step5(
    backlog_markers: Vec<ParsedMarker>,
    ctx: &MarkerVerificationContext<'_>,
    verified: &mut Vec<ParsedMarker>,
    rejections: &mut Vec<MarkerRejection>,
) {
    let (Some(expected_backlog), Some(entity_num)) = (ctx.backlog_issue, ctx.entity_number) else {
        for marker in backlog_markers {
            rejections.push(rejection_for(
                &marker,
                MarkerRejectionReason::ScopeMismatch,
                "missing authoritative backlog issue binding for fabrica:backlog verification",
            ));
        }
        return;
    };
    if entity_num != expected_backlog {
        for marker in backlog_markers {
            rejections.push(rejection_for(
                &marker,
                MarkerRejectionReason::ScopeMismatch,
                format!(
                    "fabrica:backlog delimiter is only valid on authoritative backlog issue #{expected_backlog}"
                ),
            ));
        }
        return;
    }

    match verify_backlog_delimiter_slice(&backlog_markers) {
        Ok(Some(_)) => verified.extend(backlog_markers),
        Ok(None) => {}
        Err(rejection) => rejections.push(rejection),
    }
}

fn parse_and_verify_trace_fields(
    marker: &ParsedMarker,
    ctx: &TraceVerificationContext<'_>,
) -> Result<VerifiedTraceAnchor, MarkerRejection> {
    let make_err = |reason_code: MarkerRejectionReason, details: String| MarkerRejection {
        marker_kind: "trace".to_string(),
        trust_tier: TrustTier::RunnerState,
        surface: MarkerSurface::PrBody,
        reason_code,
        details,
        span: marker.span,
    };

    let version = marker.version().unwrap_or(CANONICAL_MARKER_VERSION);

    let raw_issue = marker.field("issue").ok_or_else(|| {
        make_err(
            MarkerRejectionReason::MissingRequiredField,
            "fabrica:trace missing required 'issue' field".to_string(),
        )
    })?;
    let issue = parse_positive_u64(raw_issue).ok_or_else(|| {
        make_err(
            MarkerRejectionReason::MissingRequiredField,
            "fabrica:trace 'issue' must be a positive integer >= 1".to_string(),
        )
    })?;
    if ctx.backlog_issue == Some(issue) {
        return Err(make_err(
            MarkerRejectionReason::ScopeMismatch,
            "fabrica:trace 'issue' must not equal the central Backlog Issue".to_string(),
        ));
    }

    let trace_id = marker.field("trace_id").ok_or_else(|| {
        make_err(
            MarkerRejectionReason::MissingRequiredField,
            "fabrica:trace missing required 'trace_id' field".to_string(),
        )
    })?;
    if !is_valid_trace_id_hex(trace_id) {
        return Err(make_err(
            MarkerRejectionReason::MissingRequiredField,
            "fabrica:trace 'trace_id' must be 32 non-zero lowercase hex characters".to_string(),
        ));
    }
    let expected_trace_id = compute_issue_trace_id(ctx.repo, issue);
    if trace_id != expected_trace_id {
        return Err(make_err(
            MarkerRejectionReason::ScopeMismatch,
            "fabrica:trace 'trace_id' does not match deterministic issue trace hash".to_string(),
        ));
    }

    let raw_claimed_at = marker.field("claimed_at").ok_or_else(|| {
        make_err(
            MarkerRejectionReason::MissingRequiredField,
            "fabrica:trace missing required 'claimed_at' field".to_string(),
        )
    })?;
    let parsed_dt = parse_utc_rfc3339(raw_claimed_at).ok_or_else(|| {
        make_err(
            MarkerRejectionReason::MissingRequiredField,
            "fabrica:trace 'claimed_at' must be a valid UTC RFC 3339 timestamp (Z or +00:00)"
                .to_string(),
        )
    })?;

    Ok(VerifiedTraceAnchor {
        version,
        issue,
        trace_id: trace_id.to_string(),
        claimed_at: parsed_dt,
        span: marker.span,
    })
}

/// Offline fallback for GitHub closing links. An empty repo matches only unqualified references.
pub(crate) fn extract_local_closing_issues(body: &str, repo: &str) -> BTreeSet<u64> {
    // A standalone HTML rule is a separator in PR bodies. Otherwise CommonMark treats
    // everything through the next blank line (including closing keywords) as raw HTML.
    static HTML_RULE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?im)^ {0,3}<hr[ \t]*/?>[ \t]*\r?$").expect("valid HTML rule")
    });
    let body = HTML_RULE.replace_all(body, "***");
    let target_repo = repo.trim();
    let mut issues = BTreeSet::new();
    let mut skip_until = 0;
    for (event, range) in Parser::new_ext(&body, Options::ENABLE_TABLES).into_offset_iter() {
        if range.start < skip_until {
            continue;
        }
        if matches!(event, Event::Start(Tag::BlockQuote(_) | Tag::CodeBlock(_))) {
            skip_until = range.end;
            continue;
        }
        let Event::Text(text) = event else { continue };
        if !text.contains('#') {
            continue;
        }
        // Reject indented example lines even when they continue a paragraph.
        let line_start = body[..range.start].rfind('\n').map_or(0, |i| i + 1);
        if strip_up_to_three_spaces(&body[line_start..]).is_none() {
            continue;
        }
        for caps in CLOSING_ISSUE_LINK_RE.captures_iter(&text) {
            if caps
                .get(1)
                .is_none_or(|m| m.as_str().eq_ignore_ascii_case(target_repo))
                && let Ok(num) = caps[2].parse::<u64>()
            {
                issues.insert(num);
            }
        }
    }
    issues
}

fn is_in_validation_section(body: &str, target: ByteSpan) -> bool {
    let mut in_validation = false;

    for line in strip_non_executable_markdown(body) {
        if line.span == target {
            return in_validation;
        }
        let Some(after_indent) = strip_up_to_three_spaces(line.text) else {
            continue;
        };
        if let Some(after_hashes) = after_indent.strip_prefix("##") {
            if after_hashes.starts_with('#') {
                // Level 3+ subheadings stay inside the enclosing level-2 section.
                continue;
            }
            if after_hashes.is_empty()
                || after_hashes.starts_with(' ')
                || after_hashes.starts_with('\t')
            {
                let title = strip_atx_closing_hashes(after_hashes.trim());
                in_validation = title.eq_ignore_ascii_case("Validation");
            }
        } else if let Some(after_hash) = after_indent.strip_prefix('#')
            && (after_hash.is_empty()
                || after_hash.starts_with(' ')
                || after_hash.starts_with('\t'))
        {
            in_validation = false;
        }
    }

    false
}

pub(crate) fn strip_atx_closing_hashes(trimmed: &str) -> &str {
    let without_trailing_hashes = trimmed.trim_end_matches('#');
    if without_trailing_hashes.len() < trimmed.len()
        && (without_trailing_hashes.is_empty()
            || without_trailing_hashes.ends_with(' ')
            || without_trailing_hashes.ends_with('\t'))
    {
        without_trailing_hashes.trim_end_matches([' ', '\t'])
    } else {
        trimmed
    }
}

fn is_valid_lower_hex(s: &str, expected_len: usize) -> bool {
    s.len() == expected_len
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn is_valid_sha40(s: &str) -> bool {
    is_valid_lower_hex(s, 40)
}

pub(crate) fn is_valid_snake_slug(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    bytes[0].is_ascii_lowercase()
        && bytes[1..]
            .iter()
            .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

pub(crate) fn parse_positive_u32(s: &str) -> Option<u32> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) || (s.len() > 1 && s.starts_with('0'))
    {
        return None;
    }
    s.parse::<u32>().ok().filter(|&n| n >= 1)
}

fn parse_positive_u64(s: &str) -> Option<u64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) || (s.len() > 1 && s.starts_with('0'))
    {
        return None;
    }
    s.parse::<u64>().ok().filter(|&n| n >= 1)
}

fn parse_local_issue_ref(s: &str) -> Option<u64> {
    s.strip_prefix('#').and_then(parse_positive_u64)
}

fn parse_utc_rfc3339(s: &str) -> Option<DateTime<Utc>> {
    let parsed = DateTime::parse_from_rfc3339(s).ok()?;
    (parsed.offset().local_minus_utc() == 0).then(|| parsed.with_timezone(&Utc))
}

fn is_valid_trace_id_hex(s: &str) -> bool {
    is_valid_lower_hex(s, 32) && s.bytes().any(|b| b != b'0')
}

fn iter_line_spans(raw: &str) -> Vec<ByteSpan> {
    if raw.is_empty() {
        return Vec::new();
    }

    let bytes = raw.as_bytes();
    let mut spans = Vec::new();
    let mut start = 0;
    let mut line_number = 1;

    while start < bytes.len() {
        let mut i = start;
        while i < bytes.len() && bytes[i] != b'\n' {
            i += 1;
        }
        let content_end = if i > start && bytes[i - 1] == b'\r' {
            i - 1
        } else {
            i
        };
        let end = if i < bytes.len() && bytes[i] == b'\n' {
            i + 1
        } else {
            i
        };
        spans.push(ByteSpan {
            start,
            content_end,
            end,
            line_number,
        });
        start = end;
        line_number += 1;
    }

    spans
}

/// Returns `true` if `line` matches `^ {0,3}>`.
fn is_blockquote_line(line: &str) -> bool {
    let Some(rest) = strip_up_to_three_spaces(line) else {
        return false;
    };
    rest.starts_with('>')
}

/// Strips 0–3 leading ASCII spaces. Returns `None` for 4+ leading spaces or a leading tab
/// (`CommonMark` indented code block).
pub(crate) fn strip_up_to_three_spaces(line: &str) -> Option<&str> {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i] == b' ' {
        i += 1;
        if i > 3 {
            return None;
        }
    }
    if i < bytes.len() && bytes[i] == b'\t' {
        return None;
    }
    Some(&line[i..])
}

pub(crate) fn has_unclosed_html_comment(text: &str) -> bool {
    let mut rest = text;
    while let Some(open) = rest.find("<!--") {
        let after_open = &rest[open + 4..];
        if let Some(close) = after_open.find("-->") {
            rest = &after_open[close + 3..];
        } else {
            return true;
        }
    }
    false
}

/// Returns `true` when `after_indent` begins with `<!--` followed by optional spaces/tabs and
/// `fabrica:`.
pub(crate) fn is_candidate_fabrica_comment(after_indent: &str) -> bool {
    let Some(after_open) = after_indent.strip_prefix("<!--") else {
        return false;
    };
    let after_ws = after_open.trim_start_matches([' ', '\t']);
    after_ws.starts_with("fabrica:")
}

fn best_effort_kind(after_indent: &str) -> String {
    let Some(after_open) = after_indent.strip_prefix("<!--") else {
        return "unknown".to_string();
    };
    let after_ws = after_open.trim_start_matches([' ', '\t']);
    let Some(after_prefix) = after_ws.strip_prefix("fabrica:") else {
        return "unknown".to_string();
    };
    // Bound scanning on oversized adversarial lines so kind extraction stays O(1).
    let bounded = truncate_utf8(after_prefix, MAX_MARKER_KIND_BYTES + 16);
    let raw_token = bounded
        .split([' ', '\t'])
        .next()
        .unwrap_or_default()
        .trim_end_matches("-->");
    let kind_candidate = raw_token.split(':').next().unwrap_or_default();
    if is_valid_marker_kind(kind_candidate) {
        kind_candidate.to_string()
    } else {
        "unknown".to_string()
    }
}

fn trust_tier_for_kind(kind: &str) -> TrustTier {
    KnownMarkerKind::from_kind(kind).map_or(TrustTier::RunnerState, KnownMarkerKind::trust_tier)
}

fn parse_candidate_marker_line(
    after_indent: &str,
    surface: MarkerSurface,
    span: ByteSpan,
) -> Result<ParsedMarker, MarkerRejection> {
    let fallback_kind = best_effort_kind(after_indent);
    let fallback_tier = trust_tier_for_kind(&fallback_kind);

    let trimmed_end = after_indent.trim_end_matches([' ', '\t']);
    let Some(after_prefix) = trimmed_end.strip_prefix("<!-- fabrica:") else {
        return Err(MarkerRejection {
            marker_kind: fallback_kind,
            trust_tier: fallback_tier,
            surface,
            reason_code: MarkerRejectionReason::MalformedSyntax,
            details: "marker must start with exact '<!-- fabrica:' prefix".to_string(),
            span,
        });
    };
    let Some(inner) = after_prefix.strip_suffix(" -->") else {
        return Err(MarkerRejection {
            marker_kind: fallback_kind,
            trust_tier: fallback_tier,
            surface,
            reason_code: MarkerRejectionReason::MalformedSyntax,
            details: "marker must terminate with standalone ' -->'".to_string(),
            span,
        });
    };

    if inner.contains("-->") || inner.contains("<!--") {
        return Err(MarkerRejection {
            marker_kind: fallback_kind,
            trust_tier: fallback_tier,
            surface,
            reason_code: MarkerRejectionReason::MalformedSyntax,
            details: "marker contains nested or multiple HTML comment delimiters".to_string(),
            span,
        });
    }

    if let Some((raw_kind, kv_str)) = inner.split_once(' ') {
        parse_form_a_marker(raw_kind, kv_str, surface, span)
    } else {
        parse_form_b_marker(inner, surface, span)
    }
}

fn parse_form_b_marker(
    inner: &str,
    surface: MarkerSurface,
    span: ByteSpan,
) -> Result<ParsedMarker, MarkerRejection> {
    let Some((scope, raw_boundary)) = inner.split_once(':') else {
        let marker_kind = if is_valid_marker_kind(inner) {
            inner.to_string()
        } else {
            "unknown".to_string()
        };
        return Err(MarkerRejection {
            trust_tier: trust_tier_for_kind(&marker_kind),
            marker_kind,
            surface,
            reason_code: MarkerRejectionReason::MalformedSyntax,
            details: "marker missing key=value tokens or :start/:end delimiter".to_string(),
            span,
        });
    };

    if !is_valid_marker_kind(scope) {
        return Err(MarkerRejection {
            marker_kind: "unknown".to_string(),
            trust_tier: TrustTier::RunnerState,
            surface,
            reason_code: MarkerRejectionReason::MalformedSyntax,
            details: "invalid delimiter scope name".to_string(),
            span,
        });
    }

    let boundary = match raw_boundary {
        "start" => DelimiterBoundary::Start,
        "end" => DelimiterBoundary::End,
        _ => {
            return Err(MarkerRejection {
                trust_tier: trust_tier_for_kind(scope),
                marker_kind: scope.to_string(),
                surface,
                reason_code: MarkerRejectionReason::MalformedSyntax,
                details: "delimiter boundary must be ':start' or ':end'".to_string(),
                span,
            });
        }
    };

    if scope == "output" {
        return Err(MarkerRejection {
            marker_kind: scope.to_string(),
            trust_tier: TrustTier::RunnerState,
            surface,
            reason_code: MarkerRejectionReason::InvalidSurface,
            details: "local Copilot CLI output delimiter is forbidden on GitHub surfaces"
                .to_string(),
            span,
        });
    }

    let Some(known_kind) = KnownMarkerKind::from_kind(scope) else {
        return Err(MarkerRejection {
            marker_kind: scope.to_string(),
            trust_tier: TrustTier::RunnerState,
            surface,
            reason_code: MarkerRejectionReason::InvalidSurface,
            details: format!("unregistered delimiter scope '{scope}'"),
            span,
        });
    };

    if known_kind.form() != MarkerForm::Delimiter {
        return Err(MarkerRejection {
            marker_kind: scope.to_string(),
            trust_tier: known_kind.trust_tier(),
            surface,
            reason_code: MarkerRejectionReason::MalformedSyntax,
            details: format!("marker kind '{scope}' uses key-value Form A, not Form B delimiters"),
            span,
        });
    }

    if !known_kind.is_allowed_on_surface(surface) {
        return Err(MarkerRejection {
            marker_kind: scope.to_string(),
            trust_tier: known_kind.trust_tier(),
            surface,
            reason_code: MarkerRejectionReason::InvalidSurface,
            details: format!("marker '{scope}' is not permitted on surface '{surface}'"),
            span,
        });
    }

    Ok(ParsedMarker {
        kind: scope.to_string(),
        known_kind,
        trust_tier: known_kind.trust_tier(),
        surface,
        payload: MarkerPayload::Delimiter { boundary },
        span,
    })
}

fn parse_form_a_marker(
    raw_kind: &str,
    kv_str: &str,
    surface: MarkerSurface,
    span: ByteSpan,
) -> Result<ParsedMarker, MarkerRejection> {
    if !is_valid_marker_kind(raw_kind) {
        return Err(MarkerRejection {
            marker_kind: "unknown".to_string(),
            trust_tier: TrustTier::RunnerState,
            surface,
            reason_code: MarkerRejectionReason::MalformedSyntax,
            details: "invalid marker kind name".to_string(),
            span,
        });
    }

    let trust_tier = trust_tier_for_kind(raw_kind);
    if kv_str.is_empty() {
        return Err(MarkerRejection {
            marker_kind: raw_kind.to_string(),
            trust_tier,
            surface,
            reason_code: MarkerRejectionReason::MalformedSyntax,
            details: "Form A marker must include at least one key=value token".to_string(),
            span,
        });
    }

    let mut fields = BTreeMap::new();
    for token in kv_str.split(' ') {
        if token.is_empty() {
            return Err(MarkerRejection {
                marker_kind: raw_kind.to_string(),
                trust_tier,
                surface,
                reason_code: MarkerRejectionReason::MalformedSyntax,
                details: "marker tokens must be separated by single ASCII spaces".to_string(),
                span,
            });
        }

        let Some((key, value)) = token.split_once('=') else {
            return Err(MarkerRejection {
                marker_kind: raw_kind.to_string(),
                trust_tier,
                surface,
                reason_code: MarkerRejectionReason::MalformedSyntax,
                details: "marker token missing '=' separator".to_string(),
                span,
            });
        };

        if !is_valid_marker_key(key) {
            return Err(MarkerRejection {
                marker_kind: raw_kind.to_string(),
                trust_tier,
                surface,
                reason_code: MarkerRejectionReason::MalformedSyntax,
                details: "invalid marker key syntax".to_string(),
                span,
            });
        }

        if value.contains("--") {
            return Err(MarkerRejection {
                marker_kind: raw_kind.to_string(),
                trust_tier,
                surface,
                reason_code: MarkerRejectionReason::MalformedSyntax,
                details: format!("value for key '{key}' contains forbidden '--' sequence"),
                span,
            });
        }

        if !is_valid_marker_value(value) {
            return Err(MarkerRejection {
                marker_kind: raw_kind.to_string(),
                trust_tier,
                surface,
                reason_code: MarkerRejectionReason::MalformedSyntax,
                details: format!("value for key '{key}' contains disallowed characters"),
                span,
            });
        }

        if fields.contains_key(key) {
            return Err(MarkerRejection {
                marker_kind: raw_kind.to_string(),
                trust_tier,
                surface,
                reason_code: MarkerRejectionReason::DuplicateKey,
                details: format!("duplicate key '{key}'"),
                span,
            });
        }

        fields.insert(key.to_string(), value.to_string());
    }

    if raw_kind == "output" {
        return Err(MarkerRejection {
            marker_kind: raw_kind.to_string(),
            trust_tier: TrustTier::RunnerState,
            surface,
            reason_code: MarkerRejectionReason::InvalidSurface,
            details: "local Copilot CLI output marker is forbidden on GitHub surfaces".to_string(),
            span,
        });
    }

    let known_kind = KnownMarkerKind::from_kind(raw_kind);
    if let Some(known) = known_kind
        && known.form() != MarkerForm::KeyValue
    {
        return Err(MarkerRejection {
            marker_kind: raw_kind.to_string(),
            trust_tier: known.trust_tier(),
            surface,
            reason_code: MarkerRejectionReason::MalformedSyntax,
            details: format!(
                "marker kind '{raw_kind}' uses Form B delimiters, not key-value pairs"
            ),
            span,
        });
    }

    let version = match fields.get("v") {
        Some(raw_v) => parse_marker_version(raw_v, raw_kind, trust_tier, surface, span)?,
        None if known_kind.is_some_and(KnownMarkerKind::allows_implicit_v1) => {
            CANONICAL_MARKER_VERSION
        }
        None => {
            return Err(MarkerRejection {
                marker_kind: raw_kind.to_string(),
                trust_tier,
                surface,
                reason_code: MarkerRejectionReason::MissingRequiredField,
                details: format!("marker '{raw_kind}' requires explicit 'v=' version token"),
                span,
            });
        }
    };

    if version != CANONICAL_MARKER_VERSION {
        return Err(MarkerRejection {
            marker_kind: raw_kind.to_string(),
            trust_tier,
            surface,
            reason_code: MarkerRejectionReason::UnsupportedVersion,
            details: format!("unsupported marker version {version}"),
            span,
        });
    }

    let Some(known_kind) = known_kind else {
        return Err(MarkerRejection {
            marker_kind: raw_kind.to_string(),
            trust_tier: TrustTier::RunnerState,
            surface,
            reason_code: MarkerRejectionReason::InvalidSurface,
            details: format!("unregistered marker kind '{raw_kind}'"),
            span,
        });
    };

    if !known_kind.is_allowed_on_surface(surface) {
        return Err(MarkerRejection {
            marker_kind: raw_kind.to_string(),
            trust_tier: known_kind.trust_tier(),
            surface,
            reason_code: MarkerRejectionReason::InvalidSurface,
            details: format!("marker '{raw_kind}' is not permitted on surface '{surface}'"),
            span,
        });
    }

    Ok(ParsedMarker {
        kind: raw_kind.to_string(),
        known_kind,
        trust_tier: known_kind.trust_tier(),
        surface,
        payload: MarkerPayload::KeyValue { version, fields },
        span,
    })
}

fn parse_marker_version(
    raw_v: &str,
    kind: &str,
    trust_tier: TrustTier,
    surface: MarkerSurface,
    span: ByteSpan,
) -> Result<u32, MarkerRejection> {
    if raw_v.is_empty()
        || !raw_v.bytes().all(|b| b.is_ascii_digit())
        || (raw_v.len() > 1 && raw_v.starts_with('0'))
    {
        return Err(MarkerRejection {
            marker_kind: kind.to_string(),
            trust_tier,
            surface,
            reason_code: MarkerRejectionReason::MalformedSyntax,
            details: "marker version 'v' must be a canonical base-10 integer".to_string(),
            span,
        });
    }

    raw_v.parse::<u32>().map_err(|_| MarkerRejection {
        marker_kind: kind.to_string(),
        trust_tier,
        surface,
        reason_code: MarkerRejectionReason::UnsupportedVersion,
        details: "marker version 'v' exceeds supported range".to_string(),
        span,
    })
}

fn normalize_login(login: &str) -> String {
    login.trim().to_ascii_lowercase()
}

fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const SHA_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn valid_attempt_line(head: &str) -> String {
        format!(
            "<!-- fabrica:attempt v=1 type=ci_fix count=1 head={head} agent=octo-agent-alejandro[bot] -->"
        )
    }

    #[test]
    fn suggestion_trust_excludes_author_self_empty_and_collaborator_only() {
        let policy = TrustedActorPolicy::new("Self", ["self", "author", "Peer[bot]", "machine"]);
        for (login, allowed) in [
            ("SELF", false),
            ("Author", false),
            (" ", false),
            ("admin", false),
            ("peer[BOT]", true),
            ("Machine", true),
        ] {
            let actor =
                MarkerActor::new(login).with_collaborator_permission(CollaboratorPermission::Admin);
            assert_eq!(
                is_trusted_peer_agent(
                    &actor,
                    "author",
                    policy.self_login(),
                    policy.trusted_logins()
                ),
                allowed
            );
        }
    }

    #[test]
    fn suggestion_requires_one_inline_marker_bound_to_peer_head_range_and_payload() {
        let marker = format_suggestion_marker(SHA_A, 2, 3, "abc").unwrap();
        assert_eq!(
            marker,
            format!(
                "<!-- fabrica:suggestion v=1 head={SHA_A} start=2 end=3 side=RIGHT sha256=ba7816bf8f01cfea -->"
            )
        );
        let body = format!("{marker}\r\n\r\n```suggestion\r\nabc\r\n```");
        let actor = MarkerActor::new("peer");
        let policy = TrustedActorPolicy::new("self", ["peer"]);
        let thread: PrReviewThread = serde_json::from_value(serde_json::json!({
            "id":"t","is_resolved":false,"is_outdated":false,"path":"lib","line":3,
            "start_line":2,"diff_side":"RIGHT","start_diff_side":"RIGHT","comments":[]
        }))
        .unwrap();
        let ctx = MarkerVerificationContext::for_pr_review_comment(
            &actor,
            "author",
            SHA_A,
            &thread,
            Some(SHA_A),
        );
        let surface = MarkerSurface::PrReviewComment;
        let verify = |s: &str, ctx: &MarkerVerificationContext<'_>| {
            extract_verified_markers(s, surface, ctx, &policy)
        };
        let result = verify(&body, &ctx);
        assert_eq!(result.rejections, []);
        assert_eq!(result.markers[0].known_kind, MarkerKind::Suggestion);
        for code in [
            "x".repeat(4097),
            "x\n".repeat(40),
            "a\x7fb".into(),
            "a\0b".into(),
            "@@ -1 +1 @@".into(),
            "~~~\ntext\n~~~".into(),
        ] {
            let marker = format_suggestion_marker(SHA_A, 2, 3, &code).unwrap();
            let body = format!("{marker}\n```suggestion\n{code}\n```");
            assert_eq!(verify(&body, &ctx).markers, []);
        }
        assert_eq!(
            extract_markers(&body, MarkerSurface::PrReview).rejections[0].reason_code,
            MarkerRejectionReason::InvalidSurface
        );
        let duplicate = verify(&format!("{body}\n{marker}"), &ctx);
        assert_eq!(duplicate.markers, []);
        assert_eq!(
            duplicate.rejections[0].reason_code,
            MarkerRejectionReason::DuplicateMarker
        );
        for tampered in [
            body.replace("abc", "xyz"),
            body.replace("start=2", "start=1"),
            body.replace("RIGHT", "LEFT"),
            body.replace(SHA_A, SHA_B),
            body.replace("```suggestion", "gap\n```suggestion"),
            format!("{body}\n```suggestion\nother\n```"),
        ] {
            let result = verify(&tampered, &ctx);
            assert_eq!(result.markers, []);
            assert_eq!(
                result.rejections[0].reason_code,
                MarkerRejectionReason::ScopeMismatch
            );
        }
        let stale = MarkerVerificationContext::for_pr_review_comment(
            &actor,
            "author",
            SHA_A,
            &thread,
            Some(SHA_B),
        );
        assert_eq!(verify(&body, &stale).markers, []);
        let admin =
            MarkerActor::new("human").with_collaborator_permission(CollaboratorPermission::Admin);
        let untrusted = MarkerVerificationContext::for_pr_review_comment(
            &admin, "author", SHA_A, &thread, None,
        );
        assert_eq!(
            verify(&body, &untrusted).rejections[0].reason_code,
            MarkerRejectionReason::UntrustedAuthor
        );
    }

    #[test]
    fn strips_fenced_code_blocks_backticks_and_tildes() {
        let body = format!(
            "Intro\n\
             ```html\n\
             {}\n\
             ```\n\
             ~~~~markdown\n\
             ~~~\n\
             {}\n\
             ~~~~\n\
             {}\n",
            valid_attempt_line(SHA_A),
            valid_attempt_line(SHA_A),
            valid_attempt_line(SHA_B),
        );

        let result = extract_markers(&body, MarkerSurface::PrComment);
        assert_eq!(result.rejections, []);
        assert_eq!(result.markers.len(), 1);
        assert_eq!(result.markers[0].field("head"), Some(SHA_B));
        assert_eq!(
            result.markers[0].field("agent"),
            Some("octo-agent-alejandro[bot]")
        );
    }

    #[test]
    fn rejects_indented_code_blocks_tabs_and_four_plus_spaces_while_allowing_zero_to_three_spaces()
    {
        let body = format!(
            "    <!-- fabrica:attempt v=1 type=ci_fix count=1 head={SHA_A} -->\n\
             \t<!-- fabrica:attempt v=1 type=ci_fix count=1 head={SHA_A} -->\n\
               \t<!-- fabrica:attempt v=1 type=ci_fix count=1 head={SHA_A} -->\n\
             See `{}` inline\n\
             Prose <!-- fabrica:attempt v=1 type=ci_fix count=1 head={SHA_A} --> mid-line\n\
                <!-- fabrica:attempt v=1 type=sync count=2 head={SHA_B} -->  \t\n",
            valid_attempt_line(SHA_A),
        );

        let result = extract_markers(&body, MarkerSurface::PrComment);
        assert_eq!(result.rejections, []);
        assert_eq!(result.markers.len(), 1);
        assert_eq!(result.markers[0].field("type"), Some("sync"));
        assert_eq!(result.markers[0].field("head"), Some(SHA_B));
    }

    #[test]
    fn isolates_blockquotes_without_desynchronizing_fences_or_comments() {
        let body = format!(
            "> ```\n\
             > {}\n\
                > <!-- unclosed quoted comment\n\
             \n\
             ```markdown\n\
             > ```\n\
             {}\n\
             ```\n\
             {}\n",
            valid_attempt_line(SHA_A),
            valid_attempt_line(SHA_A),
            valid_attempt_line(SHA_B),
        );

        let result = extract_markers(&body, MarkerSurface::PrComment);
        assert_eq!(result.rejections, []);
        assert_eq!(result.markers.len(), 1);
        assert_eq!(result.markers[0].field("head"), Some(SHA_B));
    }

    #[test]
    fn suppresses_markers_inside_multiline_html_comments() {
        let body = format!(
            "<!--\n\
             {}\n\
             -->\n\
             <!-- opening comment\n\
             notes\n\
             --> {}\n\
             <!-- first\n\
             --> <!-- second\n\
             {}\n\
             -->\n\
             <!-- harmless single-line comment -->\n\
             {}\n",
            valid_attempt_line(SHA_A),
            valid_attempt_line(SHA_A),
            valid_attempt_line(SHA_A),
            valid_attempt_line(SHA_B),
        );

        let result = extract_markers(&body, MarkerSurface::PrComment);
        assert_eq!(result.rejections, []);
        assert_eq!(result.markers.len(), 1);
        assert_eq!(result.markers[0].field("head"), Some(SHA_B));
    }

    #[test]
    fn preserves_exact_byte_spans_for_lf_and_crlf() {
        let body = format!("Header\r\n{}\r\nFooter\n", valid_attempt_line(SHA_A));
        let result = extract_markers(&body, MarkerSurface::PrComment);
        assert_eq!(result.markers.len(), 1);
        let span = result.markers[0].span;
        assert_eq!(span.line_number, 2);
        assert_eq!(
            &body[span.start..span.content_end],
            valid_attempt_line(SHA_A)
        );
        assert_eq!(
            &body[span.start..span.end],
            format!("{}\r\n", valid_attempt_line(SHA_A))
        );
    }

    #[test]
    fn enforces_1024_byte_line_ceiling_exactly() {
        let prefix = "<!-- fabrica:idempotency v=1 key=";
        let suffix = " -->";
        let max_val_len = MAX_MARKER_LINE_BYTES - prefix.len() - suffix.len();

        let exact_valid = format!("{prefix}{}{suffix}", "a".repeat(max_val_len));
        assert_eq!(exact_valid.len(), MAX_MARKER_LINE_BYTES);

        let ok = extract_markers(&exact_valid, MarkerSurface::IssueComment);
        assert_eq!(ok.markers.len(), 1);
        assert_eq!(ok.rejections, []);

        let over_1025 = format!("{prefix}{}{suffix}", "a".repeat(max_val_len + 1));
        assert_eq!(over_1025.len(), MAX_MARKER_LINE_BYTES + 1);
        let rejected = extract_markers(&over_1025, MarkerSurface::IssueComment);
        assert_eq!(rejected.markers, []);
        assert_eq!(rejected.rejections.len(), 1);
        assert_eq!(
            rejected.rejections[0].reason_code,
            MarkerRejectionReason::MalformedSyntax
        );
        assert_eq!(rejected.rejections[0].marker_kind, "idempotency");

        // Multi-byte UTF-8 line with < 1024 chars but > 1024 UTF-8 bytes is also rejected.
        let multibyte = format!("{prefix}{}{suffix}", "é".repeat(520));
        assert!(multibyte.chars().count() < MAX_MARKER_LINE_BYTES);
        assert!(multibyte.len() > MAX_MARKER_LINE_BYTES);
        let mb_rejected = extract_markers(&multibyte, MarkerSurface::IssueComment);
        assert_eq!(mb_rejected.markers, []);
        assert_eq!(
            mb_rejected.rejections[0].reason_code,
            MarkerRejectionReason::MalformedSyntax
        );
    }

    #[test]
    fn resists_fence_and_comment_cross_state_desynchronization() {
        let body = format!(
            "<!--\n\
             ```\n\
             -->\n\
             {}\n\
             ```html\n\
             <!-- unclosed comment inside fence\n\
             ```\n\
             {}\n",
            valid_attempt_line(SHA_A),
            valid_attempt_line(SHA_B),
        );

        let result = extract_markers(&body, MarkerSurface::PrComment);
        assert_eq!(result.rejections, []);
        assert_eq!(result.markers.len(), 2);
        assert_eq!(result.markers[0].field("head"), Some(SHA_A));
        assert_eq!(result.markers[1].field("head"), Some(SHA_B));
    }

    #[test]
    fn rejects_malformed_spacing_trailing_prose_and_form_mismatches() {
        let malformed_cases = [
            format!("<!--  fabrica:attempt v=1 type=sync count=1 head={SHA_A} -->"),
            format!("<!--fabrica:attempt v=1 type=sync count=1 head={SHA_A} -->"),
            format!("<!-- fabrica:attempt v=1  type=sync count=1 head={SHA_A} -->"),
            format!("<!-- fabrica:attempt v=1 type=sync count=1 head={SHA_A}-->"),
            format!("<!-- fabrica:attempt v=1 type=sync count=1 head={SHA_A} --> trailing"),
            "<!-- fabrica:attempt:start -->".to_string(),
            "<!-- fabrica:backlog v=1 key=1 -->".to_string(),
        ];

        for case in &malformed_cases {
            let res = extract_markers(case, MarkerSurface::PrComment);
            assert_eq!(res.markers, [], "expected rejection for: {case}");
            assert_eq!(
                res.rejections[0].reason_code,
                MarkerRejectionReason::MalformedSyntax,
                "expected MalformedSyntax for: {case}"
            );
        }
    }

    #[test]
    fn rejects_duplicate_keys_fail_closed() {
        let line =
            format!("<!-- fabrica:attempt v=1 type=ci_fix count=1 head={SHA_A} head={SHA_B} -->");
        let result = extract_markers(&line, MarkerSurface::PrComment);
        assert_eq!(result.markers, []);
        assert_eq!(result.rejections.len(), 1);
        assert_eq!(
            result.rejections[0].reason_code,
            MarkerRejectionReason::DuplicateKey
        );
        assert_eq!(result.rejections[0].marker_kind, "attempt");
    }

    #[test]
    fn rejects_double_hyphen_and_validates_value_alphabet() {
        let bad_double_hyphen = format!(
            "<!-- fabrica:attempt v=1 type=ci_fix count=1 head={SHA_A} agent=bad--bot[bot] -->"
        );
        let res = extract_markers(&bad_double_hyphen, MarkerSurface::PrComment);
        assert_eq!(res.markers, []);
        assert_eq!(
            res.rejections[0].reason_code,
            MarkerRejectionReason::MalformedSyntax
        );

        let valid_lineage = "<!-- fabrica:lineage v=1 parent=#42 root=#10 depth=2 -->";
        let res = extract_markers(valid_lineage, MarkerSurface::IssueBody);
        assert_eq!(res.markers.len(), 1);
        assert_eq!(res.markers[0].field("parent"), Some("#42"));
        assert_eq!(res.markers[0].field("root"), Some("#10"));

        let bad_char = "<!-- fabrica:idempotency v=1 key=foo;bar -->";
        let res = extract_markers(bad_char, MarkerSurface::IssueComment);
        assert_eq!(res.markers, []);
        assert_eq!(
            res.rejections[0].reason_code,
            MarkerRejectionReason::MalformedSyntax
        );
    }

    #[test]
    fn validates_version_rules_and_legacy_exception() {
        // Legacy implicit v=1 permitted ONLY for attempt and trace.
        let legacy_attempt = format!("<!-- fabrica:attempt type=sync count=1 head={SHA_A} -->");
        let res = extract_markers(&legacy_attempt, MarkerSurface::PrComment);
        assert_eq!(res.markers.len(), 1);
        assert_eq!(res.markers[0].version(), Some(1));

        // Omitted v= rejected for all other kinds.
        let missing_v = format!(
            "<!-- fabrica:review-claim agent=octo-agent-beatriz[bot] sha={SHA_A} state=claimed -->"
        );
        let res = extract_markers(&missing_v, MarkerSurface::PrComment);
        assert_eq!(res.markers, []);
        assert_eq!(
            res.rejections[0].reason_code,
            MarkerRejectionReason::MissingRequiredField
        );

        // v=0 and v=2 rejected with UnsupportedVersion.
        for bad_v in ["v=0", "v=2"] {
            let line = format!(
                "<!-- fabrica:review-claim {bad_v} agent=octo-agent-beatriz[bot] sha={SHA_A} state=claimed -->"
            );
            let res = extract_markers(&line, MarkerSurface::PrComment);
            assert_eq!(res.markers, []);
            assert_eq!(
                res.rejections[0].reason_code,
                MarkerRejectionReason::UnsupportedVersion
            );
        }

        // Non-numeric version rejected with MalformedSyntax.
        let non_numeric = "<!-- fabrica:idempotency v=abc key=op:1 -->";
        let res = extract_markers(non_numeric, MarkerSurface::IssueComment);
        assert_eq!(
            res.rejections[0].reason_code,
            MarkerRejectionReason::MalformedSyntax
        );
    }

    #[test]
    fn enforces_marker_surface_eligibility_and_forbids_output_delimiters() {
        let attempt = valid_attempt_line(SHA_A);
        assert_eq!(
            extract_markers(&attempt, MarkerSurface::PrComment)
                .markers
                .len(),
            1
        );
        for wrong in [
            MarkerSurface::PrBody,
            MarkerSurface::IssueComment,
            MarkerSurface::IssueBody,
            MarkerSurface::PrReview,
        ] {
            let res = extract_markers(&attempt, wrong);
            assert_eq!(res.markers, []);
            assert_eq!(
                res.rejections[0].reason_code,
                MarkerRejectionReason::InvalidSurface
            );
        }

        let lineage = "<!-- fabrica:lineage v=1 parent=#42 root=#42 depth=1 -->";
        assert_eq!(
            extract_markers(lineage, MarkerSurface::IssueBody)
                .markers
                .len(),
            1
        );
        assert_eq!(
            extract_markers(lineage, MarkerSurface::IssueComment).rejections[0].reason_code,
            MarkerRejectionReason::InvalidSurface
        );

        let backlog = "<!-- fabrica:backlog:start -->";
        assert_eq!(
            extract_markers(backlog, MarkerSurface::BacklogBody)
                .markers
                .len(),
            1
        );
        assert_eq!(
            extract_markers(backlog, MarkerSurface::IssueBody).rejections[0].reason_code,
            MarkerRejectionReason::InvalidSurface
        );

        // Local Copilot CLI stdout envelope delimiters MUST NEVER be treated as GitHub markers.
        let output_delim = "<!-- fabrica:output:start -->\n<!-- fabrica:output:end -->";
        for surface in [
            MarkerSurface::IssueBody,
            MarkerSurface::IssueComment,
            MarkerSurface::PrBody,
            MarkerSurface::PrComment,
            MarkerSurface::BacklogBody,
        ] {
            let res = extract_markers(output_delim, surface);
            assert_eq!(res.markers, []);
            assert_eq!(res.rejections.len(), 2);
            assert!(
                res.rejections
                    .iter()
                    .all(|r| r.reason_code == MarkerRejectionReason::InvalidSurface)
            );
        }
    }

    #[test]
    fn tier1_is_trusted_runner_verifies_bot_pool_and_write_collaborators_fail_closed() {
        let policy = TrustedActorPolicy::new(
            "octo-agent-alejandro[bot]",
            ["octo-agent-beatriz[bot]", "machine-user-carlos"],
        )
        .with_write_authorized_logins(["cached-maintainer"]);

        // 1. Self [bot] is always trusted even with CONTRIBUTOR / NONE association and no perm.
        let self_bot = MarkerActor::new("Octo-Agent-Alejandro[BOT]")
            .with_user_type(ActorUserType::Bot)
            .with_author_association(AuthorAssociation::Contributor);
        assert!(is_trusted_runner(&self_bot, &policy));

        // 2. Configured peer [bot] is trusted even with NONE association.
        let peer_bot = MarkerActor::new("octo-agent-beatriz[bot]")
            .with_user_type(ActorUserType::Bot)
            .with_author_association(AuthorAssociation::None);
        assert!(is_trusted_runner(&peer_bot, &policy));

        // 3. Unlisted [bot] FAILS CLOSED even with Owner association or Admin permission.
        let rogue_bot = MarkerActor::new("evil-agent[bot]")
            .with_user_type(ActorUserType::Bot)
            .with_author_association(AuthorAssociation::Owner)
            .with_collaborator_permission(CollaboratorPermission::Admin);
        assert!(!is_trusted_runner(&rogue_bot, &policy));

        // 4. Bot UserType without [bot] suffix also fails closed unless allowlisted.
        let disguised_bot = MarkerActor::new("some-github-app")
            .with_user_type(ActorUserType::Bot)
            .with_collaborator_permission(CollaboratorPermission::Write);
        assert!(!is_trusted_runner(&disguised_bot, &policy));

        // 5. Non-bot User with live Write/Maintain/Admin permission is trusted.
        for perm in [
            CollaboratorPermission::Write,
            CollaboratorPermission::Maintain,
            CollaboratorPermission::Admin,
        ] {
            let maintainer = MarkerActor::new("alice")
                .with_user_type(ActorUserType::User)
                .with_collaborator_permission(perm);
            assert!(is_trusted_runner(&maintainer, &policy));
        }

        // 6. Non-bot User present in policy.write_authorized_logins cache is trusted.
        let cached = MarkerActor::new("Cached-Maintainer").with_user_type(ActorUserType::User);
        assert!(is_trusted_runner(&cached, &policy));

        // 7. Non-bot User with Triage/Read/None or only Contributor/Owner association fails closed.
        for perm in [
            CollaboratorPermission::Triage,
            CollaboratorPermission::Read,
            CollaboratorPermission::None,
        ] {
            let low_perm = MarkerActor::new("bob")
                .with_user_type(ActorUserType::User)
                .with_author_association(AuthorAssociation::Contributor)
                .with_collaborator_permission(perm);
            assert!(!is_trusted_runner(&low_perm, &policy));
        }
        let unverified_owner = MarkerActor::new("carol")
            .with_user_type(ActorUserType::User)
            .with_author_association(AuthorAssociation::Owner);
        assert!(!is_trusted_runner(&unverified_owner, &policy));

        // 8. Empty login fails closed.
        assert!(!is_trusted_runner(&MarkerActor::new("   "), &policy));
    }

    #[test]
    fn tier2_is_authorized_human_rejects_bots_agents_and_association_only_actors() {
        let policy = TrustedActorPolicy::new(
            "octo-agent-alejandro[bot]",
            ["octo-agent-beatriz[bot]", "machine-agent-carlos"],
        );

        // Authorized human with live Write/Maintain/Admin succeeds.
        let human = MarkerActor::new("timfpark")
            .with_user_type(ActorUserType::User)
            .with_collaborator_permission(CollaboratorPermission::Maintain);
        assert!(is_authorized_human(&human, &policy));

        // [bot] actor -> BotNotAllowed.
        let bot = MarkerActor::new("octo-agent-beatriz[bot]")
            .with_user_type(ActorUserType::Bot)
            .with_collaborator_permission(CollaboratorPermission::Admin);
        assert_eq!(
            policy.verify_authorized_human(&bot),
            Err(MarkerRejectionReason::BotNotAllowed)
        );

        // Configured GH_TOKEN machine-user agent with live Write -> BotNotAllowed.
        let machine_agent = MarkerActor::new("machine-agent-carlos")
            .with_user_type(ActorUserType::User)
            .with_collaborator_permission(CollaboratorPermission::Write);
        assert_eq!(
            policy.verify_authorized_human(&machine_agent),
            Err(MarkerRejectionReason::BotNotAllowed)
        );

        // author_association alone is NEVER sufficient for Tier 2.
        let assoc_only = MarkerActor::new("timfpark")
            .with_user_type(ActorUserType::User)
            .with_author_association(AuthorAssociation::Owner);
        assert_eq!(
            policy.verify_authorized_human(&assoc_only),
            Err(MarkerRejectionReason::UntrustedAuthor)
        );

        // Mannequin / Organization rejected as UntrustedAuthor.
        let org_actor = MarkerActor::new("octo-org")
            .with_user_type(ActorUserType::Organization)
            .with_collaborator_permission(CollaboratorPermission::Admin);
        assert_eq!(
            policy.verify_authorized_human(&org_actor),
            Err(MarkerRejectionReason::UntrustedAuthor)
        );
    }

    #[test]
    fn tier1_requires_explicit_user_type_for_collaborator_fallback_and_respects_live_downgrades() {
        let policy = TrustedActorPolicy::new(
            "octo-agent-alejandro[bot]",
            ["octo-agent-beatriz[bot]", "machine-user-carlos"],
        )
        .with_write_authorized_logins(["cached-user", "missing-type-cached"]);

        // Explicit self/pool actors remain trusted even when user_type is absent.
        assert!(is_trusted_runner(
            &MarkerActor::new("octo-agent-alejandro[bot]"),
            &policy
        ));
        assert!(is_trusted_runner(
            &MarkerActor::new("octo-agent-beatriz[bot]"),
            &policy
        ));

        // Unlisted actor with missing user_type fails closed on Tier 1 even with live Write/Admin
        // permission or a positive cache entry (ADR 0016 Section 3 requires user_type == User).
        let missing_type_live = MarkerActor::new("unlisted-user")
            .with_collaborator_permission(CollaboratorPermission::Admin);
        assert_eq!(
            policy.verify_trusted_runner(&missing_type_live),
            Err(MarkerRejectionReason::UntrustedAuthor)
        );
        let missing_type_cached = MarkerActor::new("missing-type-cached");
        assert_eq!(
            policy.verify_trusted_runner(&missing_type_cached),
            Err(MarkerRejectionReason::UntrustedAuthor)
        );

        // Tier 2 retains the omitted-user_type allowance when live write permission is present.
        assert!(is_authorized_human(&missing_type_live, &policy));
        assert!(is_authorized_human(&missing_type_cached, &policy));

        // Explicit negative collaborator permission overrides a positive login cache for BOTH
        // Tier 1 and Tier 2.
        for downgraded in [
            CollaboratorPermission::Read,
            CollaboratorPermission::Triage,
            CollaboratorPermission::None,
        ] {
            let downgraded_actor = MarkerActor::new("cached-user")
                .with_user_type(ActorUserType::User)
                .with_collaborator_permission(downgraded);
            assert_eq!(
                policy.verify_trusted_runner(&downgraded_actor),
                Err(MarkerRejectionReason::UntrustedAuthor)
            );
            assert_eq!(
                policy.verify_authorized_human(&downgraded_actor),
                Err(MarkerRejectionReason::UntrustedAuthor)
            );
        }

        // Without an explicit live permission on the actor, the positive cache entry applies.
        let cached_user = MarkerActor::new("cached-user").with_user_type(ActorUserType::User);
        assert!(is_trusted_runner(&cached_user, &policy));
        assert!(is_authorized_human(&cached_user, &policy));
    }

    #[test]
    fn extract_verified_markers_applies_step5_trust_checks() {
        let policy =
            TrustedActorPolicy::new("octo-agent-alejandro[bot]", ["octo-agent-beatriz[bot]"]);
        let t0 = DateTime::parse_from_rfc3339("2026-12-13T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let t1 = DateTime::parse_from_rfc3339("2026-12-13T10:05:00Z")
            .unwrap()
            .with_timezone(&Utc);

        let untrusted_commenter = MarkerActor::new("external-user")
            .with_user_type(ActorUserType::User)
            .with_author_association(AuthorAssociation::Contributor)
            .with_collaborator_permission(CollaboratorPermission::Read);

        let claim = format!(
            "<!-- fabrica:review-claim v=1 agent=external-user sha={SHA_A} state=claimed -->"
        );
        let untrusted_ctx = MarkerVerificationContext::for_pr_comment(
            &untrusted_commenter,
            "octo-agent-alejandro[bot]",
            SHA_A,
        )
        .with_review_claim_window(t0, t1, 900);
        let rejected =
            extract_verified_markers(&claim, MarkerSurface::PrComment, &untrusted_ctx, &policy);
        assert_eq!(rejected.markers, []);
        assert_eq!(rejected.rejections.len(), 1);
        assert_eq!(
            rejected.rejections[0].reason_code,
            MarkerRejectionReason::UntrustedAuthor
        );

        // Tier 2 human-* marker from a trusted pool bot fails with BotNotAllowed.
        let human_cmd = "<!-- fabrica:human-approve v=1 proposal=dec-42-abcdef012345 -->";
        let peer_bot =
            MarkerActor::new("octo-agent-beatriz[bot]").with_user_type(ActorUserType::Bot);
        let bot_ctx = MarkerVerificationContext::for_issue_comment(&peer_bot, 42);
        let bot_cmd_res =
            extract_verified_markers(human_cmd, MarkerSurface::IssueComment, &bot_ctx, &policy);
        assert_eq!(bot_cmd_res.markers, []);
        assert_eq!(
            bot_cmd_res.rejections[0].reason_code,
            MarkerRejectionReason::BotNotAllowed
        );

        // Tier 2 human-* marker from an authorized human succeeds.
        let maintainer = MarkerActor::new("timfpark")
            .with_user_type(ActorUserType::User)
            .with_collaborator_permission(CollaboratorPermission::Admin);
        let human_ctx = MarkerVerificationContext::for_issue_comment(&maintainer, 42)
            .with_expected_target_binding("dec-42-abcdef012345")
            .with_proposal_created_at(t0)
            .with_comment_created_at(t1);
        let human_cmd_res =
            extract_verified_markers(human_cmd, MarkerSurface::IssueComment, &human_ctx, &policy);
        assert_eq!(human_cmd_res.markers.len(), 1);
        assert_eq!(
            human_cmd_res.markers[0].trust_tier,
            TrustTier::AuthorizedHuman
        );
        assert_eq!(human_cmd_res.rejections, []);

        // Tier 2 human-* marker missing target binding fails with MissingRequiredField.
        let missing_binding = "<!-- fabrica:human-approve v=1 decision=yes -->";
        let missing_res = extract_verified_markers(
            missing_binding,
            MarkerSurface::IssueComment,
            &human_ctx,
            &policy,
        );
        assert_eq!(missing_res.markers, []);
        assert_eq!(
            missing_res.rejections[0].reason_code,
            MarkerRejectionReason::MissingRequiredField
        );
    }

    #[test]
    fn extract_verified_markers_enforces_per_kind_fields_roles_and_scope_for_trusted_actors() {
        let repo = "timfpark/fabrica";
        let trace_42 = compute_issue_trace_id(repo, 42);
        let trace_43 = compute_issue_trace_id(repo, 43);
        let policy =
            TrustedActorPolicy::new("octo-agent-alejandro[bot]", ["octo-agent-beatriz[bot]"]);
        let author_bot =
            MarkerActor::new("octo-agent-alejandro[bot]").with_user_type(ActorUserType::Bot);
        let peer_bot =
            MarkerActor::new("octo-agent-beatriz[bot]").with_user_type(ActorUserType::Bot);
        let t0 = DateTime::parse_from_rfc3339("2026-12-13T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let t_fresh = DateTime::parse_from_rfc3339("2026-12-13T10:05:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let t_expired = DateTime::parse_from_rfc3339("2026-12-13T10:20:00Z")
            .unwrap()
            .with_timezone(&Utc);

        // 1. review-claim: mismatched agent, missing/malformed sha, stale sha, self-claim, expired.
        let peer_pr_ctx = MarkerVerificationContext::for_pr_comment(
            &peer_bot,
            "octo-agent-alejandro[bot]",
            SHA_A,
        )
        .with_review_claim_window(t0, t_fresh, 900);

        let wrong_agent = format!(
            "<!-- fabrica:review-claim v=1 agent=octo-agent-alejandro[bot] sha={SHA_A} state=claimed -->"
        );
        let res = extract_verified_markers(
            &wrong_agent,
            MarkerSurface::PrComment,
            &peer_pr_ctx,
            &policy,
        );
        assert_eq!(res.markers, []);
        assert_eq!(
            res.rejections[0].reason_code,
            MarkerRejectionReason::UntrustedAuthor
        );

        let missing_sha =
            "<!-- fabrica:review-claim v=1 agent=octo-agent-beatriz[bot] state=claimed -->";
        let res =
            extract_verified_markers(missing_sha, MarkerSurface::PrComment, &peer_pr_ctx, &policy);
        assert_eq!(res.markers, []);
        assert_eq!(
            res.rejections[0].reason_code,
            MarkerRejectionReason::MissingRequiredField
        );

        let malformed_sha = "<!-- fabrica:review-claim v=1 agent=octo-agent-beatriz[bot] sha=not-a-sha state=claimed -->";
        let res = extract_verified_markers(
            malformed_sha,
            MarkerSurface::PrComment,
            &peer_pr_ctx,
            &policy,
        );
        assert_eq!(res.markers, []);
        assert_eq!(
            res.rejections[0].reason_code,
            MarkerRejectionReason::MissingRequiredField
        );

        let stale_sha = format!(
            "<!-- fabrica:review-claim v=1 agent=octo-agent-beatriz[bot] sha={SHA_B} state=claimed -->"
        );
        let res =
            extract_verified_markers(&stale_sha, MarkerSurface::PrComment, &peer_pr_ctx, &policy);
        assert_eq!(res.markers, []);
        assert_eq!(
            res.rejections[0].reason_code,
            MarkerRejectionReason::ScopeMismatch
        );

        let expired_ctx = MarkerVerificationContext::for_pr_comment(
            &peer_bot,
            "octo-agent-alejandro[bot]",
            SHA_A,
        )
        .with_review_claim_window(t0, t_expired, 900);
        let valid_claim = format!(
            "<!-- fabrica:review-claim v=1 agent=octo-agent-beatriz[bot] sha={SHA_A} state=claimed -->"
        );
        let res = extract_verified_markers(
            &valid_claim,
            MarkerSurface::PrComment,
            &expired_ctx,
            &policy,
        );
        assert_eq!(res.markers, []);
        assert_eq!(
            res.rejections[0].reason_code,
            MarkerRejectionReason::ScopeMismatch
        );

        let ok_claim = extract_verified_markers(
            &valid_claim,
            MarkerSurface::PrComment,
            &peer_pr_ctx,
            &policy,
        );
        assert_eq!(ok_claim.markers.len(), 1);
        assert_eq!(ok_claim.rejections, []);

        // 2. trace: minimal `v=1` trace is rejected; invalid hash & duplicates rejected; valid passes.
        let pr_body_ctx =
            MarkerVerificationContext::for_pr_body(&author_bot, repo, false).with_backlog_issue(1);
        let bare_trace = "<!-- fabrica:trace v=1 -->";
        let res =
            extract_verified_markers(bare_trace, MarkerSurface::PrBody, &pr_body_ctx, &policy);
        assert_eq!(res.markers, []);
        assert_eq!(
            res.rejections[0].reason_code,
            MarkerRejectionReason::MissingRequiredField
        );

        let dup_trace = format!(
            "<!-- fabrica:trace v=1 issue=42 trace_id={trace_42} claimed_at=2026-12-13T10:00:00Z -->\n\
             <!-- fabrica:trace v=1 issue=43 trace_id={trace_43} claimed_at=2026-12-13T10:00:00Z -->\n"
        );
        let res =
            extract_verified_markers(&dup_trace, MarkerSurface::PrBody, &pr_body_ctx, &policy);
        assert_eq!(res.markers, []);
        assert_eq!(
            res.rejections[0].reason_code,
            MarkerRejectionReason::DuplicateMarker
        );

        let valid_trace = format!(
            "Closes #42\n<!-- fabrica:trace v=1 issue=42 trace_id={trace_42} claimed_at=2026-12-13T10:00:00Z -->\n"
        );
        let res =
            extract_verified_markers(&valid_trace, MarkerSurface::PrBody, &pr_body_ctx, &policy);
        assert_eq!(res.markers.len(), 1);
        assert_eq!(res.rejections, []);

        // 3. backlog delimiters: unpaired/inverted/duplicated rejected inside extract_verified_markers.
        let backlog_ctx = MarkerVerificationContext::for_backlog_body(&author_bot, 1);
        let unmatched_backlog = "<!-- fabrica:backlog:start -->\n| # |\n";
        let res = extract_verified_markers(
            unmatched_backlog,
            MarkerSurface::BacklogBody,
            &backlog_ctx,
            &policy,
        );
        assert_eq!(res.markers, []);
        assert_eq!(
            res.rejections[0].reason_code,
            MarkerRejectionReason::MalformedSyntax
        );

        let paired_backlog =
            "<!-- fabrica:backlog:start -->\n| # |\n<!-- fabrica:backlog:end -->\n";
        let res = extract_verified_markers(
            paired_backlog,
            MarkerSurface::BacklogBody,
            &backlog_ctx,
            &policy,
        );
        assert_eq!(res.markers.len(), 2);
        assert_eq!(res.rejections, []);

        // 4. attempt: role enforcement (ci_fix by peer rejected; review_failure by PR author rejected;
        // stale review_failure head rejected; valid review_failure passes).
        let peer_ci_fix = format!("<!-- fabrica:attempt v=1 type=ci_fix count=1 head={SHA_A} -->");
        let res = extract_verified_markers(
            &peer_ci_fix,
            MarkerSurface::PrComment,
            &peer_pr_ctx,
            &policy,
        );
        assert_eq!(res.markers, []);
        assert_eq!(
            res.rejections[0].reason_code,
            MarkerRejectionReason::UntrustedAuthor
        );

        let author_pr_ctx = MarkerVerificationContext::for_pr_comment(
            &author_bot,
            "octo-agent-alejandro[bot]",
            SHA_A,
        );
        let author_review_failure =
            format!("<!-- fabrica:attempt v=1 type=review_failure count=1 head={SHA_A} -->");
        let res = extract_verified_markers(
            &author_review_failure,
            MarkerSurface::PrComment,
            &author_pr_ctx,
            &policy,
        );
        assert_eq!(res.markers, []);
        assert_eq!(
            res.rejections[0].reason_code,
            MarkerRejectionReason::UntrustedAuthor
        );

        let stale_review_failure =
            format!("<!-- fabrica:attempt v=1 type=review_failure count=1 head={SHA_B} -->");
        let res = extract_verified_markers(
            &stale_review_failure,
            MarkerSurface::PrComment,
            &peer_pr_ctx,
            &policy,
        );
        assert_eq!(res.markers, []);
        assert_eq!(
            res.rejections[0].reason_code,
            MarkerRejectionReason::ScopeMismatch
        );

        let valid_review_failure =
            format!("<!-- fabrica:attempt v=1 type=review_failure count=1 head={SHA_A} -->");
        let res = extract_verified_markers(
            &valid_review_failure,
            MarkerSurface::PrComment,
            &peer_pr_ctx,
            &policy,
        );
        assert_eq!(res.markers.len(), 1);
        assert_eq!(res.rejections, []);

        // 5. test-validity: must be in `## Validation` with matching base & head SHAs.
        let tv_ctx = MarkerVerificationContext::for_pr_body(&author_bot, repo, false)
            .with_pr_head_sha(SHA_B)
            .with_effective_base_sha(SHA_A);
        let tv_outside = format!(
            "## Summary\n<!-- fabrica:test-validity v=1 base={SHA_A} head={SHA_B} class=bug_fix mode=enforce verdict=passed -->\n"
        );
        let res = extract_verified_markers(&tv_outside, MarkerSurface::PrBody, &tv_ctx, &policy);
        assert_eq!(res.markers, []);
        assert_eq!(
            res.rejections[0].reason_code,
            MarkerRejectionReason::ScopeMismatch
        );

        let tv_inside = format!(
            "## Validation\n### Test Validity & Suite Integrity\n<!-- fabrica:test-validity v=1 base={SHA_A} head={SHA_B} class=bug_fix mode=enforce verdict=passed -->\n"
        );
        let res = extract_verified_markers(&tv_inside, MarkerSurface::PrBody, &tv_ctx, &policy);
        assert_eq!(res.markers.len(), 1);
        assert_eq!(res.rejections, []);

        // 6. lineage self-loop & decompose idempotency companion lineage check.
        let child_ctx = MarkerVerificationContext::for_issue_body(&author_bot, 50)
            .with_expected_idempotency_key("decompose:42:dec-42-1a2b3c4d:c1");
        let self_loop = "<!-- fabrica:lineage v=1 parent=#50 root=#10 depth=2 -->";
        let res =
            extract_verified_markers(self_loop, MarkerSurface::IssueBody, &child_ctx, &policy);
        assert_eq!(res.markers, []);
        assert_eq!(
            res.rejections[0].reason_code,
            MarkerRejectionReason::ScopeMismatch
        );

        let orphan_idemp = "<!-- fabrica:idempotency v=1 key=decompose:42:dec-42-1a2b3c4d:c1 -->";
        let res =
            extract_verified_markers(orphan_idemp, MarkerSurface::IssueBody, &child_ctx, &policy);
        assert_eq!(res.markers, []);
        assert_eq!(
            res.rejections[0].reason_code,
            MarkerRejectionReason::ScopeMismatch
        );

        let valid_child_body = "<!-- fabrica:idempotency v=1 key=decompose:42:dec-42-1a2b3c4d:c1 -->\n\
                                <!-- fabrica:lineage v=1 parent=#42 root=#42 depth=1 -->\n";
        let res = extract_verified_markers(
            valid_child_body,
            MarkerSurface::IssueBody,
            &child_ctx,
            &policy,
        );
        assert_eq!(res.markers.len(), 2);
        assert_eq!(res.rejections, []);

        // 7. decomposition parent prefix binding & security-finding companion check.
        let parent_comment_ctx = MarkerVerificationContext::for_issue_comment(&author_bot, 42);
        let wrong_parent_dec = "<!-- fabrica:decomposition v=1 id=dec-99-1a2b3c4d hash=9f8e7d6c5b4a trigger=stage2_too_complex state=proposed depth=1 -->";
        let res = extract_verified_markers(
            wrong_parent_dec,
            MarkerSurface::IssueComment,
            &parent_comment_ctx,
            &policy,
        );
        assert_eq!(res.markers, []);
        assert_eq!(
            res.rejections[0].reason_code,
            MarkerRejectionReason::ScopeMismatch
        );

        let sec_body = "<!-- fabrica:security-finding v=1 fp=3a7f9c12e4b081d2 category=injection severity=high workflow=security_review -->\n\
                        <!-- fabrica:idempotency v=1 key=security-finding:3a7f9c12e4b081d2 -->\n";
        let adv_ctx = MarkerVerificationContext::for_security_advisory(&author_bot)
            .with_expected_finding_fp("3a7f9c12e4b081d2")
            .with_expected_idempotency_key("security-finding:3a7f9c12e4b081d2");
        let res =
            extract_verified_markers(sec_body, MarkerSurface::SecurityAdvisory, &adv_ctx, &policy);
        assert_eq!(res.markers.len(), 2);
        assert_eq!(res.rejections, []);
    }

    #[test]
    fn decomposition_markers_round_trip_only_for_trusted_executable_lines() {
        let policy = TrustedActorPolicy::new("planner[bot]", ["peer[bot]"]);
        let actor = MarkerActor::new("planner[bot]").with_user_type(ActorUserType::Bot);
        let outsider = MarkerActor::new("other[bot]").with_user_type(ActorUserType::Bot);
        let ids = ["dec-42-1234abcd".to_owned()];
        let comment = MarkerVerificationContext::for_issue_comment(&actor, 42)
            .with_trusted_proposal_ids(&ids);
        let body = MarkerVerificationContext::for_issue_body(&actor, 55);
        let proposal = format_decomposition_marker(
            &ids[0],
            "1234abcd5678",
            TriggerSource::Stage2TooComplex,
            1,
        )
        .unwrap();
        let decline = format_decomposition_declined_marker(
            &ids[0],
            "abcdef012345",
            "123456abcdef",
            "owner",
            "2026-01-02T03:04:05Z".parse().unwrap(),
        )
        .unwrap();
        let lineage = format_lineage_marker(42, 42, 1).unwrap();
        assert_eq!(
            proposal,
            "<!-- fabrica:decomposition v=1 id=dec-42-1234abcd hash=1234abcd5678 trigger=stage2_too_complex state=proposed depth=1 -->"
        );
        for (line, surface, ctx, field, expected) in [
            (
                &proposal,
                MarkerSurface::IssueComment,
                &comment,
                "id",
                ids[0].as_str(),
            ),
            (
                &decline,
                MarkerSurface::IssueComment,
                &comment,
                "adr_hash",
                "123456abcdef",
            ),
            (&lineage, MarkerSurface::IssueBody, &body, "parent", "#42"),
        ] {
            let text = format!("~~~\n{line}\n~~~\n> {line}\n    {line}\n{line}");
            let result = extract_verified_markers(&text, surface, ctx, &policy);
            assert_eq!(result.markers.len(), 1);
            assert_eq!(result.markers[0].field(field), Some(expected));
            let spoof = MarkerVerificationContext {
                actor: &outsider,
                ..ctx.clone()
            };
            let rejected = extract_verified_markers(line, surface, &spoof, &policy);
            assert_eq!(rejected.markers, []);
            assert_eq!(rejected.rejections.len(), 1);
        }
        for invalid in [
            proposal.replace("1234abcd ", "fake "),
            proposal.replace("proposed", "approved"),
            decline.replace("abcdef012345", "short"),
        ] {
            let rejected =
                extract_verified_markers(&invalid, MarkerSurface::IssueComment, &comment, &policy);
            assert_eq!(rejected.rejections.len(), 1);
        }
        assert!(format_lineage_marker(0, 42, 1).is_err());
    }

    #[test]
    fn extract_verified_markers_fails_closed_when_mandatory_step5_evidence_is_absent_or_wrong_surface()
     {
        let policy =
            TrustedActorPolicy::new("octo-agent-alejandro[bot]", ["octo-agent-beatriz[bot]"]);
        let author_bot =
            MarkerActor::new("octo-agent-alejandro[bot]").with_user_type(ActorUserType::Bot);
        let maintainer = MarkerActor::new("timfpark")
            .with_user_type(ActorUserType::User)
            .with_collaborator_permission(CollaboratorPermission::Admin);
        let t0 = DateTime::parse_from_rfc3339("2026-12-13T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let t1 = DateTime::parse_from_rfc3339("2026-12-13T10:05:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let trusted_proposals = vec!["dec-42-1a2b3c4d".to_string()];

        // 1. decomposition-declined requires trusted_proposal_ids evidence and an exact match.
        let decline_nonexistent = "<!-- fabrica:decomposition-declined v=1 proposal=dec-42-nonexistent issue_hash=111111111111 adr_hash=222222222222 by=timfpark at=2026-12-13T10:05:00Z -->";
        let decline_valid = "<!-- fabrica:decomposition-declined v=1 proposal=dec-42-1a2b3c4d issue_hash=111111111111 adr_hash=222222222222 by=timfpark at=2026-12-13T10:05:00Z -->";
        let bare_issue_ctx = MarkerVerificationContext::for_issue_comment(&author_bot, 42);
        let res = extract_verified_markers(
            decline_nonexistent,
            MarkerSurface::IssueComment,
            &bare_issue_ctx,
            &policy,
        );
        assert_eq!(res.markers, []);
        assert_eq!(
            res.rejections[0].reason_code,
            MarkerRejectionReason::ScopeMismatch
        );

        let proposal_ctx = bare_issue_ctx
            .clone()
            .with_trusted_proposal_ids(&trusted_proposals);
        let res = extract_verified_markers(
            decline_nonexistent,
            MarkerSurface::IssueComment,
            &proposal_ctx,
            &policy,
        );
        assert_eq!(res.markers, []);
        assert_eq!(
            res.rejections[0].reason_code,
            MarkerRejectionReason::ScopeMismatch
        );

        let res = extract_verified_markers(
            decline_valid,
            MarkerSurface::IssueComment,
            &proposal_ctx,
            &policy,
        );
        assert_eq!(res.markers.len(), 1);
        assert_eq!(res.rejections, []);

        // 2. security-finding requires an independently supplied expected_finding_fp.
        let sec_body = "<!-- fabrica:security-finding v=1 fp=3a7f9c12e4b081d2 category=injection severity=high workflow=security_review -->\n\
                        <!-- fabrica:idempotency v=1 key=security-finding:3a7f9c12e4b081d2 -->\n";
        let bare_adv_ctx = MarkerVerificationContext::for_security_advisory(&author_bot)
            .with_expected_idempotency_key("security-finding:3a7f9c12e4b081d2");
        let res = extract_verified_markers(
            sec_body,
            MarkerSurface::SecurityAdvisory,
            &bare_adv_ctx,
            &policy,
        );
        assert_eq!(res.markers, []);
        assert_eq!(res.rejections.len(), 2);
        assert!(
            res.rejections
                .iter()
                .all(|r| r.reason_code == MarkerRejectionReason::ScopeMismatch)
        );

        let wrong_fp_ctx = bare_adv_ctx
            .clone()
            .with_expected_finding_fp("0000000000000000");
        let res = extract_verified_markers(
            sec_body,
            MarkerSurface::SecurityAdvisory,
            &wrong_fp_ctx,
            &policy,
        );
        assert_eq!(res.markers, []);
        assert_eq!(res.rejections.len(), 2);
        assert!(
            res.rejections
                .iter()
                .all(|r| r.reason_code == MarkerRejectionReason::ScopeMismatch)
        );

        let ok_adv_ctx = bare_adv_ctx.with_expected_finding_fp("3a7f9c12e4b081d2");
        let res = extract_verified_markers(
            sec_body,
            MarkerSurface::SecurityAdvisory,
            &ok_adv_ctx,
            &policy,
        );
        assert_eq!(res.markers.len(), 2);
        assert_eq!(res.rejections, []);

        // 3. Tier 2 human-* markers require active target evidence and strict post-dating.
        let bare_human_ctx = MarkerVerificationContext::for_issue_comment(&maintainer, 42);
        let cross_issue_cmd = "<!-- fabrica:human-approve v=1 proposal=dec-99-example -->";
        let res = extract_verified_markers(
            cross_issue_cmd,
            MarkerSurface::IssueComment,
            &bare_human_ctx,
            &policy,
        );
        assert_eq!(res.markers, []);
        assert_eq!(
            res.rejections[0].reason_code,
            MarkerRejectionReason::ScopeMismatch
        );

        let matching_prefix_cmd = "<!-- fabrica:human-approve v=1 proposal=dec-42-1a2b3c4d -->";
        let res = extract_verified_markers(
            matching_prefix_cmd,
            MarkerSurface::IssueComment,
            &bare_human_ctx,
            &policy,
        );
        assert_eq!(res.markers, []);
        assert_eq!(
            res.rejections[0].reason_code,
            MarkerRejectionReason::ScopeMismatch
        );

        // Missing proposal/comment timestamps rejected.
        let no_ts_ctx = bare_human_ctx
            .clone()
            .with_trusted_proposal_ids(&trusted_proposals);
        let res = extract_verified_markers(
            matching_prefix_cmd,
            MarkerSurface::IssueComment,
            &no_ts_ctx,
            &policy,
        );
        assert_eq!(res.markers, []);
        assert_eq!(
            res.rejections[0].reason_code,
            MarkerRejectionReason::ScopeMismatch
        );

        // Equal timestamp (comment_created_at == proposal_created_at) rejected; must strictly post-date.
        let equal_ts_ctx = no_ts_ctx
            .clone()
            .with_proposal_created_at(t0)
            .with_comment_created_at(t0);
        let res = extract_verified_markers(
            matching_prefix_cmd,
            MarkerSurface::IssueComment,
            &equal_ts_ctx,
            &policy,
        );
        assert_eq!(res.markers, []);
        assert_eq!(
            res.rejections[0].reason_code,
            MarkerRejectionReason::ScopeMismatch
        );

        // Strictly post-dated with active proposal evidence succeeds.
        let valid_human_proposal_ctx = no_ts_ctx
            .with_proposal_created_at(t0)
            .with_comment_created_at(t1);
        let res = extract_verified_markers(
            matching_prefix_cmd,
            MarkerSurface::IssueComment,
            &valid_human_proposal_ctx,
            &policy,
        );
        assert_eq!(res.markers.len(), 1);
        assert_eq!(res.rejections, []);

        // Tier 2 head/id commands without active target evidence fail closed.
        let head_cmd = format!("<!-- fabrica:human-override v=1 head={SHA_A} -->");
        let res = extract_verified_markers(
            &head_cmd,
            MarkerSurface::IssueComment,
            &bare_human_ctx,
            &policy,
        );
        assert_eq!(res.markers, []);
        assert_eq!(
            res.rejections[0].reason_code,
            MarkerRejectionReason::ScopeMismatch
        );
        let pr_human_ctx = MarkerVerificationContext::for_pr_comment(
            &maintainer,
            "octo-agent-alejandro[bot]",
            SHA_A,
        );
        let res =
            extract_verified_markers(&head_cmd, MarkerSurface::PrComment, &pr_human_ctx, &policy);
        assert_eq!(res.markers.len(), 1);
        assert_eq!(res.rejections, []);

        let id_cmd = "<!-- fabrica:human-override v=1 id=gate-1 -->";
        let res = extract_verified_markers(
            id_cmd,
            MarkerSurface::IssueComment,
            &bare_human_ctx,
            &policy,
        );
        assert_eq!(res.markers, []);
        assert_eq!(
            res.rejections[0].reason_code,
            MarkerRejectionReason::ScopeMismatch
        );
        let id_human_ctx = bare_human_ctx.with_expected_target_binding("gate-1");
        let res =
            extract_verified_markers(id_cmd, MarkerSurface::IssueComment, &id_human_ctx, &policy);
        assert_eq!(res.markers.len(), 1);
        assert_eq!(res.rejections, []);

        // 4. idempotency requires expected_idempotency_key AND operation-specific surface + companion.
        let child_body = "<!-- fabrica:idempotency v=1 key=decompose:42:dec-42-1a2b3c4d:c1 -->\n\
                          <!-- fabrica:lineage v=1 parent=#42 root=#42 depth=1 -->\n";
        let no_key_child_ctx = MarkerVerificationContext::for_issue_body(&author_bot, 50);
        let res = extract_verified_markers(
            child_body,
            MarkerSurface::IssueBody,
            &no_key_child_ctx,
            &policy,
        );
        assert_eq!(res.markers.len(), 1);
        assert_eq!(res.markers[0].known_kind, KnownMarkerKind::Lineage);
        assert_eq!(res.rejections.len(), 1);
        assert_eq!(res.rejections[0].marker_kind, "idempotency");
        assert_eq!(
            res.rejections[0].reason_code,
            MarkerRejectionReason::ScopeMismatch
        );

        // Wrong surface for decompose:* even when expected_idempotency_key matches -> InvalidSurface.
        let decompose_idemp =
            "<!-- fabrica:idempotency v=1 key=decompose:42:dec-42-1a2b3c4d:c1 -->";
        let pr_comment_decompose_ctx = MarkerVerificationContext::for_pr_comment(
            &author_bot,
            "octo-agent-alejandro[bot]",
            SHA_A,
        )
        .with_expected_idempotency_key("decompose:42:dec-42-1a2b3c4d:c1");
        let res = extract_verified_markers(
            decompose_idemp,
            MarkerSurface::PrComment,
            &pr_comment_decompose_ctx,
            &policy,
        );
        assert_eq!(res.markers, []);
        assert_eq!(
            res.rejections[0].reason_code,
            MarkerRejectionReason::InvalidSurface
        );

        // Wrong surface for security-finding:* even when expected_idempotency_key matches -> InvalidSurface.
        let finding_idemp =
            "<!-- fabrica:idempotency v=1 key=security-finding:3a7f9c12e4b081d2 -->";
        let pr_comment_finding_ctx = MarkerVerificationContext::for_pr_comment(
            &author_bot,
            "octo-agent-alejandro[bot]",
            SHA_A,
        )
        .with_expected_idempotency_key("security-finding:3a7f9c12e4b081d2");
        let res = extract_verified_markers(
            finding_idemp,
            MarkerSurface::PrComment,
            &pr_comment_finding_ctx,
            &policy,
        );
        assert_eq!(res.markers, []);
        assert_eq!(
            res.rejections[0].reason_code,
            MarkerRejectionReason::InvalidSurface
        );

        // ADR 0007 outbox idempotency markers require independently supplied target metadata
        // binding both observed surface and observed entity_number fail-closed.
        let outbox_key = "v1:octo/repo:issue_comment:42:1";
        let outbox_marker = format!("<!-- fabrica:idempotency v=1 key={outbox_key} -->");
        let expected_issue42_comment = IdempotencyTarget::new(MarkerSurface::IssueComment, 42);

        // Missing expected_idempotency_target fails closed with ScopeMismatch.
        let missing_target_ctx = MarkerVerificationContext::for_issue_comment(&author_bot, 42)
            .with_expected_idempotency_key(outbox_key);
        let res = extract_verified_markers(
            &outbox_marker,
            MarkerSurface::IssueComment,
            &missing_target_ctx,
            &policy,
        );
        assert_eq!(res.markers, []);
        assert_eq!(
            res.rejections[0].reason_code,
            MarkerRejectionReason::ScopeMismatch
        );

        // Missing observed entity_number fails closed with ScopeMismatch.
        let missing_entity_ctx = MarkerVerificationContext::new(&author_bot)
            .with_expected_idempotency_key(outbox_key)
            .with_expected_idempotency_target(expected_issue42_comment);
        let res = extract_verified_markers(
            &outbox_marker,
            MarkerSurface::IssueComment,
            &missing_entity_ctx,
            &policy,
        );
        assert_eq!(res.markers, []);
        assert_eq!(
            res.rejections[0].reason_code,
            MarkerRejectionReason::ScopeMismatch
        );

        // Matching key on incorrect entity (#99 vs expected #42) fails closed with ScopeMismatch.
        let wrong_entity_ctx = MarkerVerificationContext::for_issue_comment(&author_bot, 99)
            .with_expected_idempotency_key(outbox_key)
            .with_expected_idempotency_target(expected_issue42_comment);
        let res = extract_verified_markers(
            &outbox_marker,
            MarkerSurface::IssueComment,
            &wrong_entity_ctx,
            &policy,
        );
        assert_eq!(res.markers, []);
        assert_eq!(
            res.rejections[0].reason_code,
            MarkerRejectionReason::ScopeMismatch
        );

        // Matching key on incorrect surface (PrReview vs expected IssueComment) fails closed with InvalidSurface.
        let wrong_surface_ctx = MarkerVerificationContext::for_pr_review(&author_bot, 42)
            .with_expected_idempotency_key(outbox_key)
            .with_expected_idempotency_target(expected_issue42_comment);
        let res = extract_verified_markers(
            &outbox_marker,
            MarkerSurface::PrReview,
            &wrong_surface_ctx,
            &policy,
        );
        assert_eq!(res.markers, []);
        assert_eq!(
            res.rejections[0].reason_code,
            MarkerRejectionReason::InvalidSurface
        );

        // Zero entity_number in expected target fails closed with ScopeMismatch.
        let zero_target_ctx = MarkerVerificationContext::for_issue_comment(&author_bot, 0)
            .with_expected_idempotency_key(outbox_key)
            .with_expected_idempotency_target(IdempotencyTarget::new(
                MarkerSurface::IssueComment,
                0,
            ));
        let res = extract_verified_markers(
            &outbox_marker,
            MarkerSurface::IssueComment,
            &zero_target_ctx,
            &policy,
        );
        assert_eq!(res.markers, []);
        assert_eq!(
            res.rejections[0].reason_code,
            MarkerRejectionReason::ScopeMismatch
        );

        // Exact target entity and surface succeeds for both issue comments and PR reviews.
        let valid_outbox_ctx = MarkerVerificationContext::for_issue_comment(&author_bot, 42)
            .with_expected_idempotency_key(outbox_key)
            .with_expected_idempotency_target(expected_issue42_comment);
        let res = extract_verified_markers(
            &outbox_marker,
            MarkerSurface::IssueComment,
            &valid_outbox_ctx,
            &policy,
        );
        assert_eq!(res.markers.len(), 1);
        assert_eq!(res.rejections, []);

        let review_outbox_key = "v1:octo/repo:pr_review:77:1";
        let review_outbox_marker =
            format!("<!-- fabrica:idempotency v=1 key={review_outbox_key} -->");
        let valid_review_outbox_ctx = MarkerVerificationContext::for_pr_review(&author_bot, 77)
            .with_expected_idempotency_key(review_outbox_key)
            .with_expected_idempotency_target(IdempotencyTarget::new(MarkerSurface::PrReview, 77));
        let res = extract_verified_markers(
            &review_outbox_marker,
            MarkerSurface::PrReview,
            &valid_review_outbox_ctx,
            &policy,
        );
        assert_eq!(res.markers.len(), 1);
        assert_eq!(res.rejections, []);

        // Backlog delimiter without authoritative backlog issue binding fails closed.
        let bare_backlog_ctx = MarkerVerificationContext::new(&author_bot);
        let res = extract_verified_markers(
            "<!-- fabrica:backlog:start -->\n| # |\n<!-- fabrica:backlog:end -->\n",
            MarkerSurface::BacklogBody,
            &bare_backlog_ctx,
            &policy,
        );
        assert_eq!(res.markers, []);
        assert_eq!(res.rejections.len(), 2);
        assert!(
            res.rejections
                .iter()
                .all(|r| r.reason_code == MarkerRejectionReason::ScopeMismatch)
        );
    }

    #[test]
    fn verify_trace_anchor_enforces_crypto_hash_cardinality_fork_and_closing_ref() {
        let repo = "timfpark/fabrica";
        let trace_42 = compute_issue_trace_id(repo, 42);
        let trace_43 = compute_issue_trace_id(repo, 43);
        let policy = TrustedActorPolicy::new("octo-agent-alejandro[bot]", Vec::<&str>::new());
        let trusted_author =
            MarkerActor::new("octo-agent-alejandro[bot]").with_user_type(ActorUserType::Bot);
        let fork_author = MarkerActor::new("random-fork-user")
            .with_user_type(ActorUserType::User)
            .with_collaborator_permission(CollaboratorPermission::None);

        let valid_body = format!(
            "## Summary\n\nCloses #42\n<!-- fabrica:trace v=1 issue=42 trace_id={trace_42} claimed_at=2026-12-13T10:00:00Z -->\n"
        );
        let ctx = TraceVerificationContext {
            repo,
            backlog_issue: Some(1),
            closing_issues: None,
            is_fork: false,
            pr_author: &trusted_author,
        };
        let ok = verify_trace_anchor(&valid_body, &ctx, &policy);
        assert_eq!(ok.rejections, []);
        assert_eq!(ok.anchor.as_ref().map(|a| a.issue), Some(42));

        // Tampered trace_id fails with ScopeMismatch.
        let tampered = format!(
            "<!-- fabrica:trace v=1 issue=42 trace_id={trace_43} claimed_at=2026-12-13T10:00:00Z -->"
        );
        let bad_hash = verify_trace_anchor(&tampered, &ctx, &policy);
        assert!(bad_hash.anchor.is_none());
        assert_eq!(
            bad_hash.rejections[0].reason_code,
            MarkerRejectionReason::ScopeMismatch
        );

        // Backlog issue number fails with ScopeMismatch.
        let trace_1 = compute_issue_trace_id(repo, 1);
        let backlog_body = format!(
            "<!-- fabrica:trace v=1 issue=1 trace_id={trace_1} claimed_at=2026-12-13T10:00:00Z -->"
        );
        let bad_backlog = verify_trace_anchor(&backlog_body, &ctx, &policy);
        assert!(bad_backlog.anchor.is_none());
        assert_eq!(
            bad_backlog.rejections[0].reason_code,
            MarkerRejectionReason::ScopeMismatch
        );

        // Conflicting duplicate trace anchors fail with DuplicateMarker.
        let dup_body = format!(
            "<!-- fabrica:trace v=1 issue=42 trace_id={trace_42} claimed_at=2026-12-13T10:00:00Z -->\n\
             <!-- fabrica:trace v=1 issue=43 trace_id={trace_43} claimed_at=2026-12-13T10:00:00Z -->\n"
        );
        let dup = verify_trace_anchor(&dup_body, &ctx, &policy);
        assert!(dup.anchor.is_none());
        assert_eq!(
            dup.rejections[0].reason_code,
            MarkerRejectionReason::DuplicateMarker
        );

        // Conflicting single closing ref fails with ScopeMismatch.
        let conflict_close = format!(
            "Closes #99\n<!-- fabrica:trace v=1 issue=42 trace_id={trace_42} claimed_at=2026-12-13T10:00:00Z -->\n"
        );
        let close_err = verify_trace_anchor(&conflict_close, &ctx, &policy);
        assert!(close_err.anchor.is_none());
        assert_eq!(
            close_err.rejections[0].reason_code,
            MarkerRejectionReason::ScopeMismatch
        );

        // Fork PR from untrusted user fails with UntrustedAuthor.
        let fork_ctx = TraceVerificationContext {
            repo,
            backlog_issue: Some(1),
            closing_issues: None,
            is_fork: true,
            pr_author: &fork_author,
        };
        let fork_err = verify_trace_anchor(&valid_body, &fork_ctx, &policy);
        assert!(fork_err.anchor.is_none());
        assert_eq!(
            fork_err.rejections[0].reason_code,
            MarkerRejectionReason::UntrustedAuthor
        );
    }

    #[test]
    fn authoritative_closing_issues_override_body_for_both_trace_verifiers() {
        let repo = "octo/demo";
        let author = MarkerActor::new("octo-agent[bot]");
        let policy = TrustedActorPolicy::new("octo-agent[bot]", Vec::<&str>::new());
        let trace_id = compute_issue_trace_id(repo, 42);
        let body = format!(
            "Closes #99\n<!-- fabrica:trace v=1 issue=42 trace_id={trace_id} claimed_at=2026-12-13T10:00:00Z -->"
        );
        for (issues, accepted) in [
            (&[][..], true),
            (&[42], true),
            (&[98, 99], true),
            (&[98], false),
            (&[98, 98], false),
        ] {
            let ctx = TraceVerificationContext {
                repo,
                backlog_issue: None,
                is_fork: false,
                pr_author: &author,
                closing_issues: None,
            }
            .with_closing_issues(issues);
            let trace = verify_trace_anchor(&body, &ctx, &policy);
            let marker_ctx = MarkerVerificationContext::for_pr_body(&author, repo, false)
                .with_closing_issues(issues);
            let markers =
                extract_verified_markers(&body, MarkerSurface::PrBody, &marker_ctx, &policy);
            assert_eq!(trace.anchor.is_some(), accepted, "{issues:?}");
            assert_eq!(markers.markers.len(), usize::from(accepted), "{issues:?}");
            assert_eq!(trace.rejections, markers.rejections);
            if !accepted {
                assert_eq!(
                    trace.rejections[0].reason_code,
                    MarkerRejectionReason::ScopeMismatch
                );
                assert!(trace.rejections[0].details.contains("#98"));
            }
        }
    }

    #[test]
    fn closing_references_require_literal_keywords_and_local_issue_numbers() {
        let body = "Fixes: OCTO/my_repo#42, resolves other/my_repo#43\n\
                    Closes \\#44 and closes &#35;45\n\
                    <hr />\n`Closes #46`\nFixes #47";
        assert_eq!(
            extract_local_closing_issues(body, "octo/my_repo"),
            BTreeSet::from([42, 47])
        );
    }

    #[test]
    fn verify_trace_anchor_ignores_non_executable_closing_reference_examples() {
        let repo = "timfpark/fabrica";
        let trace_42 = compute_issue_trace_id(repo, 42);
        let policy = TrustedActorPolicy::new("octo-agent-alejandro[bot]", Vec::<&str>::new());
        let trusted_author =
            MarkerActor::new("octo-agent-alejandro[bot]").with_user_type(ActorUserType::Bot);
        let ctx = TraceVerificationContext {
            repo,
            backlog_issue: Some(1),
            closing_issues: None,
            is_fork: false,
            pr_author: &trusted_author,
        };

        // Authoritative `Closes #99` alongside inline code, indented code, and HTML comment
        // examples of `Closes #42` MUST still detect the single real conflict and reject trace #42.
        let real_conflict_with_examples = [
            "## Summary",
            "Documented examples: `Closes #42`, ``Fixes #42``",
            "    Closes #42",
            "\tResolves #42",
            "<!-- Closes #42 -->",
            "Closes #99",
            &format!(
                "<!-- fabrica:trace v=1 issue=42 trace_id={trace_42} claimed_at=2026-12-13T10:00:00Z -->"
            ),
        ]
        .join("\n");
        let conflict = verify_trace_anchor(&real_conflict_with_examples, &ctx, &policy);
        assert!(conflict.anchor.is_none());
        assert_eq!(
            conflict.rejections[0].reason_code,
            MarkerRejectionReason::ScopeMismatch
        );

        // Non-executable examples of `Closes #99` alone MUST NOT falsely reject a valid trace #42.
        let examples_only = [
            "## Summary",
            "Example usage: `Closes #99` and ``Fixes #99`` and Closes`example`#99",
            "Multiline example: `",
            "Closes #99",
            "`",
            "    Closes #99",
            "\tFixes #99",
            "<!-- Closes #99 -->",
            &format!(
                "<!-- fabrica:trace v=1 issue=42 trace_id={trace_42} claimed_at=2026-12-13T10:00:00Z -->"
            ),
        ]
        .join("\n");
        let ok = verify_trace_anchor(&examples_only, &ctx, &policy);
        assert_eq!(ok.rejections, []);
        assert_eq!(ok.anchor.as_ref().map(|a| a.issue), Some(42));

        // Multiline CommonMark code spans across paragraph lines containing `Closes #42` MUST NOT
        // mask a conflicting real `Closes #99`.
        let multiline_code_span_conflict = [
            "## Summary",
            "Example: `",
            "Closes #42",
            "`",
            "Double-tick example: ``",
            "Fixes #42",
            "``",
            "Closes #99",
            &format!(
                "<!-- fabrica:trace v=1 issue=42 trace_id={trace_42} claimed_at=2026-12-13T10:00:00Z -->"
            ),
        ]
        .join("\n");
        let multiline_conflict = verify_trace_anchor(&multiline_code_span_conflict, &ctx, &policy);
        assert!(multiline_conflict.anchor.is_none());
        assert_eq!(
            multiline_conflict.rejections[0].reason_code,
            MarkerRejectionReason::ScopeMismatch
        );

        // Unmatched backticks separated by a blank line (paragraph boundary) or escaped with `\`
        // MUST NOT swallow a real conflicting `Closes #99`.
        let paragraph_boundary_conflict = [
            "Unmatched ` in first paragraph",
            "",
            "Escaped \\` backtick before real ref",
            "Closes #99",
            "Escaped \\` backtick after real ref",
            "",
            "Another unmatched ` in third paragraph",
            &format!(
                "<!-- fabrica:trace v=1 issue=42 trace_id={trace_42} claimed_at=2026-12-13T10:00:00Z -->"
            ),
        ]
        .join("\n");
        let boundary_conflict = verify_trace_anchor(&paragraph_boundary_conflict, &ctx, &policy);
        assert!(boundary_conflict.anchor.is_none());
        assert_eq!(
            boundary_conflict.rejections[0].reason_code,
            MarkerRejectionReason::ScopeMismatch
        );

        // Unmatched backticks on opposite sides of CommonMark thematic breaks (`***`, `- - -`,
        // `___`), Setext heading underlines (`===`), HTML block interrupts (`<hr>`, `<!-- ... -->`),
        // or GFM table rows MUST NOT pair across block boundaries to mask a real `Closes #99`.
        let trace_line = format!(
            "<!-- fabrica:trace v=1 issue=42 trace_id={trace_42} claimed_at=2026-12-13T10:00:00Z -->"
        );
        let block_boundary_cases = [
            vec!["Example: `", "***", "Closes #99", "***", "`", &trace_line],
            vec!["Example: `", "- - -", "Closes #99", "___", "`", &trace_line],
            vec!["Heading `", "===", "Closes #99", "---", "`", &trace_line],
            vec![
                "Example: `",
                "<hr>",
                "Closes #99",
                "<!-- separator -->",
                "`",
                &trace_line,
            ],
            vec![
                "| Col |",
                "| --- |",
                "| ` |",
                "| Closes #99 |",
                "| ` |",
                &trace_line,
            ],
        ];
        for lines in block_boundary_cases {
            let body = lines.join("\n");
            let res = verify_trace_anchor(&body, &ctx, &policy);
            assert!(
                res.anchor.is_none(),
                "expected conflicting closing ref to reject trace for body:\n{body}"
            );
            assert_eq!(
                res.rejections[0].reason_code,
                MarkerRejectionReason::ScopeMismatch,
                "expected ScopeMismatch for body:\n{body}"
            );
        }

        // Delimiter-shaped lines inside multiline code spans without a valid matching GFM
        // pipe-table header MUST stay in the paragraph so they do not split the code span and
        // leak `Closes #42` to mask a real conflicting `Closes #99`.
        let non_table_delimiter_cases = [
            // No preceding pipe-table header.
            vec![
                "Example: `",
                "| --- | --- |",
                "Closes #42",
                "`",
                "Closes #99",
                &trace_line,
            ],
            // Preceding pipe-table header has mismatched column count (1 vs 2).
            vec![
                "| Col ` |",
                "| --- | --- |",
                "Closes #42",
                "`",
                "Closes #99",
                &trace_line,
            ],
            // Escaped pipe in header keeps it 1 column vs 2-column delimiter row.
            vec![
                "| Col A \\| Col B ` |",
                "| --- | --- |",
                "Closes #42",
                "`",
                "Closes #99",
                &trace_line,
            ],
            // Multi-line paragraph whose final line before the delimiter has a mismatched column
            // count (1 vs 2) is not a GFM table, so the multiline code span stays intact.
            vec![
                "Example: `",
                "| Col A |",
                "| --- | --- |",
                "Closes #42",
                "`",
                "Closes #99",
                &trace_line,
            ],
            // Valid 2-column GFM pipe table still isolates rows so backticks do not mask #99.
            vec![
                "| Col A | Col B |",
                "| --- | --- |",
                "| ` | a |",
                "| Closes #99 | b |",
                "| ` | c |",
                &trace_line,
            ],
            // Valid 2-column GFM pipe table immediately following prose (no blank line) MUST still
            // be recognized (matching GitHub's `cmark-gfm` `try_opening_table_header`), isolating
            // table rows so backticks cannot pair across `Closes #99`.
            vec![
                "Intro",
                "| Col A | Col B |",
                "| --- | --- |",
                "| ` | a |",
                "| Closes #99 | b |",
                "| ` | c |",
                &trace_line,
            ],
            // Preceding prose and table header are processed separately so an unmatched backtick in
            // prose cannot pair with a backtick in the table header to mask `Closes #99`.
            vec![
                "Intro `",
                "| Col A | Closes #99 ` |",
                "| --- | --- |",
                &trace_line,
            ],
            // Unmatched backticks in separate cells of the same table row cannot mask `Closes #99`.
            vec![
                "| Col A | Col B | Col C |",
                "| --- | --- | --- |",
                "| ` | Closes #99 | ` |",
                &trace_line,
            ],
            // GFM §4.10 discards body cells beyond the declared column count: the excess third
            // cell (`Closes #42`) must not dilute the conflicting real `Closes #99`.
            vec![
                "| A | B |",
                "| --- | --- |",
                "| a | `b | Closes #42` |",
                "",
                "Closes #99",
                &trace_line,
            ],
            // Same excess-cell discard rule when optional outer pipes are omitted.
            vec![
                "| A | B |",
                "| --- | --- |",
                "a | `b | Closes #42`",
                "",
                "Closes #99",
                &trace_line,
            ],
            // Empty cells count toward the declared column budget before excess cells are
            // discarded.
            vec![
                "| A | B |",
                "| --- | --- |",
                "| | | Closes #42 |",
                "",
                "Closes #99",
                &trace_line,
            ],
            // Empty leading cell, live conflicting reference in the final declared column, and
            // discarded excess cell without a trailing pipe.
            vec![
                "| A | B |",
                "| --- | --- |",
                "| | Closes #99 | Closes #42",
                &trace_line,
            ],
            // Escaped pipe stays inside declared column 2 while unescaped excess column 3 is
            // discarded.
            vec![
                "| A | B |",
                "| --- | --- |",
                "| a | b \\| Closes #99 | Closes #42 |",
                &trace_line,
            ],
        ];
        for lines in non_table_delimiter_cases {
            let body = lines.join("\n");
            let res = verify_trace_anchor(&body, &ctx, &policy);
            assert!(
                res.anchor.is_none(),
                "expected conflicting closing ref to reject trace for body:\n{body}"
            );
            assert_eq!(
                res.rejections[0].reason_code,
                MarkerRejectionReason::ScopeMismatch,
                "expected ScopeMismatch for body:\n{body}"
            );
        }

        // Per GitHub's `cmark-gfm`, a valid 2-column pipe table immediately following prose
        // interrupts the paragraph before the header, so the unmatched backtick in `Example: \``
        // does not span across the table to hide `Closes #42`: both #42 and #99 are live closing
        // references (multi-issue PR, no unambiguous single conflict).
        let prose_interrupted_by_valid_table = [
            "Example: `",
            "| Col A | Col B |",
            "| --- | --- |",
            "Closes #42",
            "`",
            "Closes #99",
            &trace_line,
        ]
        .join("\n");
        assert_eq!(
            extract_local_closing_issues(&prose_interrupted_by_valid_table, repo),
            BTreeSet::from([42, 99])
        );
        let multi_issue_ok = verify_trace_anchor(&prose_interrupted_by_valid_table, &ctx, &policy);
        assert_eq!(multi_issue_ok.rejections, []);
        assert_eq!(multi_issue_ok.anchor.as_ref().map(|a| a.issue), Some(42));
    }

    #[test]
    fn verify_backlog_delimiters_enforces_strict_zero_or_one_pairing() {
        let valid = extract_markers(
            "<!-- fabrica:backlog:start -->\n| # |\n<!-- fabrica:backlog:end -->\n",
            MarkerSurface::BacklogBody,
        );
        assert!(verify_backlog_delimiters(&valid).unwrap().is_some());

        let inverted = extract_markers(
            "<!-- fabrica:backlog:end -->\n<!-- fabrica:backlog:start -->\n",
            MarkerSurface::BacklogBody,
        );
        assert_eq!(
            verify_backlog_delimiters(&inverted)
                .unwrap_err()
                .reason_code,
            MarkerRejectionReason::MalformedSyntax
        );

        let dup = extract_markers(
            "<!-- fabrica:backlog:start -->\n<!-- fabrica:backlog:start -->\n<!-- fabrica:backlog:end -->\n",
            MarkerSurface::BacklogBody,
        );
        assert_eq!(
            verify_backlog_delimiters(&dup).unwrap_err().reason_code,
            MarkerRejectionReason::DuplicateMarker
        );
    }

    #[test]
    fn formatter_validates_values_and_round_trips() {
        let line = format_kv_marker(
            "review-claim",
            1,
            &[
                ("agent", "octo-agent-beatriz[bot]"),
                ("sha", SHA_A),
                ("state", "claimed"),
            ],
        )
        .unwrap();
        assert_eq!(
            line,
            format!(
                "<!-- fabrica:review-claim v=1 agent=octo-agent-beatriz[bot] sha={SHA_A} state=claimed -->"
            )
        );
        let parsed = extract_markers(&line, MarkerSurface::PrComment);
        assert_eq!(parsed.markers.len(), 1);
        assert_eq!(
            parsed.markers[0].field("agent"),
            Some("octo-agent-beatriz[bot]")
        );

        assert!(matches!(
            format_kv_marker("attempt", 0, &[("head", SHA_A)]),
            Err(MarkerFormatError::InvalidVersion(0))
        ));
        assert!(matches!(
            format_kv_marker("attempt", 2, &[("head", SHA_A)]),
            Err(MarkerFormatError::InvalidVersion(2))
        ));
        assert!(matches!(
            format_kv_marker("attempt", 1, &[("agent", "bad--value")]),
            Err(MarkerFormatError::InvalidValue { .. })
        ));
        assert!(matches!(
            format_kv_marker("attempt", 1, &[("head", SHA_A), ("head", SHA_B)]),
            Err(MarkerFormatError::DuplicateKey(_))
        ));
        assert!(matches!(
            format_delimiter_marker("output", DelimiterBoundary::Start),
            Err(MarkerFormatError::InvalidKind(_))
        ));
        assert_eq!(
            format_delimiter_marker("backlog", DelimiterBoundary::Start).unwrap(),
            "<!-- fabrica:backlog:start -->"
        );
    }

    #[test]
    fn rejection_event_redacts_secrets_and_builds_dedup_key() {
        let mut redactor = SecretRedactor::new();
        redactor.register_str("super-secret-value");
        let rejection = MarkerRejection {
            marker_kind: "attempt".to_string(),
            trust_tier: TrustTier::RunnerState,
            surface: MarkerSurface::PrComment,
            reason_code: MarkerRejectionReason::UntrustedAuthor,
            details: "rejected token ghp_1234567890abcdef1234567890abcdef and super-secret-value"
                .to_string(),
            span: ByteSpan {
                start: 0,
                content_end: 10,
                end: 11,
                line_number: 1,
            },
        };
        let event = rejection.to_telemetry_event(
            MarkerEntityType::Pr,
            Some(42),
            Some("c-1".to_string()),
            Some("external-user"),
            &redactor,
        );
        assert!(!event.details.contains("ghp_"));
        assert!(!event.details.contains("super-secret-value"));
        assert!(event.details.len() <= MAX_REJECTION_DETAILS_BYTES);
        assert_eq!(
            event.dedup_key(),
            MarkerRejectionDedupKey {
                entity_type: MarkerEntityType::Pr,
                entity_number: Some(42),
                comment_id: Some("c-1".to_string()),
                marker_kind: "attempt".to_string(),
                reason_code: MarkerRejectionReason::UntrustedAuthor,
            }
        );
    }
}
