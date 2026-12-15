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
use crate::diagnostics::is_bot_login;
use crate::markdown::{MarkdownFence, detect_opening_fence};
use crate::secret::SecretRedactor;
use crate::telemetry::compute_issue_trace_id;
use chrono::{DateTime, Utc};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::LazyLock;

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
            Self::BacklogBody => "backlog_body",
            Self::SecurityAdvisory => "security_advisory",
        }
    }

    pub const fn is_comment(self) -> bool {
        matches!(self, Self::IssueComment | Self::PrComment | Self::PrReview)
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

impl KnownMarkerKind {
    /// Resolves a parsed `<kind>` or `<scope>` string into a catalog entry.
    pub fn from_kind(kind: &str) -> Option<Self> {
        match kind {
            "attempt" => Some(Self::Attempt),
            "trace" => Some(Self::Trace),
            "review-claim" => Some(Self::ReviewClaim),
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
            Self::Attempt | Self::ReviewClaim => &[MarkerSurface::PrComment],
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

    #[error("invalid marker version {0} (must be >= 1)")]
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

    /// Returns `true` if the actor is a non-bot `User` (or `user_type` was omitted by GitHub and
    /// the login does not carry a `[bot]` suffix).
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
        if actor
            .collaborator_permission
            .is_some_and(CollaboratorPermission::has_write_access)
        {
            return true;
        }
        let normalized = normalize_login(&actor.login);
        !normalized.is_empty() && self.write_authorized_logins.contains(&normalized)
    }

    /// ADR 0016 Section 3 Tier 1 predicate (`is_trusted_runner`).
    ///
    /// Evaluates `true` iff at least one holds:
    /// - `actor.login` matches `self_login` (case-insensitive), OR
    /// - `actor.login` is listed in `trusted_logins` (case-insensitive), OR
    /// - `actor` is a non-bot `User` (`!is_bot` and `user_type` is `User` or omitted) with
    ///   verified live repository `write`, `maintain`, or `admin` permission.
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

        if actor.is_non_bot_user() && self.has_live_write_permission(actor) {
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
    if version == 0 {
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

    result
}

/// Executes the full ADR 0016 five-step pipeline: Steps 1–4 extraction followed by Step 5
/// trust-tier authorship verification against `policy`.
///
/// Markers failing Step 5 are excluded from `markers` and recorded in `rejections` fail-closed.
pub fn extract_verified_markers(
    body: &str,
    surface: MarkerSurface,
    actor: &MarkerActor,
    policy: &TrustedActorPolicy,
) -> MarkerExtractionResult {
    let extracted = extract_markers(body, surface);
    let mut verified = Vec::with_capacity(extracted.markers.len());
    let mut rejections = extracted.rejections;

    for marker in extracted.markers {
        let trust_check = match marker.trust_tier {
            TrustTier::RunnerState => policy.verify_trusted_runner(actor),
            TrustTier::AuthorizedHuman => policy.verify_authorized_human(actor),
            // Tier 3 structural delimiters are gated to `MarkerSurface::BacklogBody` in Step 4.
            TrustTier::Structural => Ok(()),
        };

        match trust_check {
            Ok(()) => verified.push(marker),
            Err(reason_code) => {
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
                rejections.push(MarkerRejection {
                    marker_kind: marker.kind,
                    trust_tier: marker.trust_tier,
                    surface: marker.surface,
                    reason_code,
                    details,
                    span: marker.span,
                });
            }
        }
    }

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
    /// Whether the pull request originates from a fork (`head_repo != target_repo`).
    pub is_fork: bool,
    /// Author of the pull request.
    pub pr_author: &'a MarkerActor,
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
    let mut trace_candidates = Vec::new();

    for rejection in extracted.rejections {
        if rejection.marker_kind == "trace" || rejection.marker_kind == "unknown" {
            rejections.push(rejection);
        }
    }

    for marker in extracted.markers {
        if marker.known_kind != KnownMarkerKind::Trace {
            continue;
        }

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
            Ok(anchor) => trace_candidates.push(anchor),
            Err(rejection) => rejections.push(rejection),
        }
    }

    let Some(first) = trace_candidates.first().cloned() else {
        return TraceVerificationResult {
            anchor: None,
            rejections,
        };
    };

    let has_conflicting_duplicate = trace_candidates.iter().skip(1).any(|other| {
        other.issue != first.issue
            || other.trace_id != first.trace_id
            || other.claimed_at != first.claimed_at
    });
    if has_conflicting_duplicate {
        rejections.push(MarkerRejection {
            marker_kind: "trace".to_string(),
            trust_tier: TrustTier::RunnerState,
            surface: MarkerSurface::PrBody,
            reason_code: MarkerRejectionReason::DuplicateMarker,
            details: "multiple conflicting fabrica:trace markers in PR body".to_string(),
            span: first.span,
        });
        return TraceVerificationResult {
            anchor: None,
            rejections,
        };
    }

    let closing_issues = extract_local_closing_issues(body, ctx.repo);
    if closing_issues.len() == 1
        && let Some(&closing_issue) = closing_issues.first()
        && closing_issue != first.issue
    {
        rejections.push(MarkerRejection {
            marker_kind: "trace".to_string(),
            trust_tier: TrustTier::RunnerState,
            surface: MarkerSurface::PrBody,
            reason_code: MarkerRejectionReason::ScopeMismatch,
            details: format!(
                "fabrica:trace issue #{0} conflicts with closing reference #{closing_issue}",
                first.issue
            ),
            span: first.span,
        });
        return TraceVerificationResult {
            anchor: None,
            rejections,
        };
    }

    TraceVerificationResult {
        anchor: Some(first),
        rejections,
    }
}

/// Validates strict 0-or-1 pairing of `fabrica:backlog:start` and `fabrica:backlog:end`
/// delimiters extracted from `MarkerSurface::BacklogBody` (ADR 0016 Sections 3 & 4).
pub fn verify_backlog_delimiters(
    extraction: &MarkerExtractionResult,
) -> Result<Option<(ByteSpan, ByteSpan)>, MarkerRejection> {
    let mut starts = Vec::new();
    let mut ends = Vec::new();

    for marker in &extraction.markers {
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
    let issue = raw_issue
        .parse::<u64>()
        .ok()
        .filter(|&n| n >= 1)
        .ok_or_else(|| {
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
    let parsed_dt = DateTime::parse_from_rfc3339(raw_claimed_at).map_err(|_| {
        make_err(
            MarkerRejectionReason::MissingRequiredField,
            "fabrica:trace 'claimed_at' must be a valid UTC RFC 3339 timestamp".to_string(),
        )
    })?;
    if parsed_dt.offset().local_minus_utc() != 0 {
        return Err(make_err(
            MarkerRejectionReason::MissingRequiredField,
            "fabrica:trace 'claimed_at' must use UTC offset (Z or +00:00)".to_string(),
        ));
    }

    Ok(VerifiedTraceAnchor {
        version,
        issue,
        trace_id: trace_id.to_string(),
        claimed_at: parsed_dt.with_timezone(&Utc),
        span: marker.span,
    })
}

fn extract_local_closing_issues(body: &str, repo: &str) -> BTreeSet<u64> {
    let target_repo = repo.trim();
    let mut issues = BTreeSet::new();

    for line in strip_non_executable_markdown(body) {
        for caps in CLOSING_ISSUE_LINK_RE.captures_iter(line.text) {
            let repo_matches = caps
                .get(1)
                .is_none_or(|m| m.as_str().eq_ignore_ascii_case(target_repo));
            if repo_matches && let Ok(num) = caps[2].parse::<u64>() {
                issues.insert(num);
            }
        }
    }

    issues
}

fn is_valid_trace_id_hex(s: &str) -> bool {
    s.len() == 32
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        && s.bytes().any(|b| b != b'0')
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
fn strip_up_to_three_spaces(line: &str) -> Option<&str> {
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

fn has_unclosed_html_comment(text: &str) -> bool {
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
fn is_candidate_fabrica_comment(after_indent: &str) -> bool {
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
    fn extract_verified_markers_applies_step5_trust_checks() {
        let policy =
            TrustedActorPolicy::new("octo-agent-alejandro[bot]", ["octo-agent-beatriz[bot]"]);
        let untrusted_commenter = MarkerActor::new("external-user")
            .with_user_type(ActorUserType::User)
            .with_author_association(AuthorAssociation::Contributor)
            .with_collaborator_permission(CollaboratorPermission::Read);

        let claim = format!(
            "<!-- fabrica:review-claim v=1 agent=external-user sha={SHA_A} state=claimed -->"
        );
        let rejected = extract_verified_markers(
            &claim,
            MarkerSurface::PrComment,
            &untrusted_commenter,
            &policy,
        );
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
        let bot_cmd_res =
            extract_verified_markers(human_cmd, MarkerSurface::IssueComment, &peer_bot, &policy);
        assert_eq!(bot_cmd_res.markers, []);
        assert_eq!(
            bot_cmd_res.rejections[0].reason_code,
            MarkerRejectionReason::BotNotAllowed
        );

        // Tier 2 human-* marker from an authorized human succeeds.
        let maintainer = MarkerActor::new("timfpark")
            .with_user_type(ActorUserType::User)
            .with_collaborator_permission(CollaboratorPermission::Admin);
        let human_cmd_res =
            extract_verified_markers(human_cmd, MarkerSurface::IssueComment, &maintainer, &policy);
        assert_eq!(human_cmd_res.markers.len(), 1);
        assert_eq!(
            human_cmd_res.markers[0].trust_tier,
            TrustTier::AuthorizedHuman
        );
        assert_eq!(human_cmd_res.rejections, []);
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
