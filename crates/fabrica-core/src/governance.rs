//! Pure, I/O-free ADR 0021 `.github/CODEOWNERS` parity and Repository Rulesets.
//!
//! Owns:
//! - [`CodeownersFile`] parsing (comments, inline comments, escaped spaces, empty-owner
//!   un-owning resets, and syntax/policy anomaly detection).
//! - Deterministic `globset` (`literal_separator(false)`) to `CODEOWNERS` pattern translation
//!   and `# fabrica:codeowners:start` / `# fabrica:codeowners:end` managed-block rendering and
//!   byte-preserving sync.
//! - Sound structural coverage verification proving
//!   `merge.require_human_paths ∪ {.github/CODEOWNERS} ⊆ owned(CODEOWNERS)` under
//!   last-match-wins semantics over a decidable pattern AST (detecting later ownerless
//!   overrides even on empty directories and failing closed with `IndeterminateCoverage` on
//!   unprovable patterns).
//! - Tracked-file corroboration against [`crate::completion::evaluate_human_merge_gate`]'s
//!   `globset` matcher under last-match-wins `CODEOWNERS` evaluation.
//! - Default-branch Ruleset generation and effective-rule and deep Ruleset auditing.

mod rulesets;
pub use rulesets::*;

use crate::completion::evaluate_human_merge_gate;
use crate::diagnostics::is_bot_login;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use thiserror::Error;

/// Canonical GitHub `CODEOWNERS` location standardized by ADR 0021.
pub const CODEOWNERS_CANONICAL_PATH: &str = ".github/CODEOWNERS";

/// Lower-precedence `CODEOWNERS` locations prohibited when `.github/CODEOWNERS` is used.
pub const CODEOWNERS_SHADOWED_PATHS: [&str; 2] = ["CODEOWNERS", "docs/CODEOWNERS"];

/// Start marker for the `fabrica init` managed block inside `.github/CODEOWNERS`.
pub const CODEOWNERS_BLOCK_START: &str = "# fabrica:codeowners:start";

/// End marker for the `fabrica init` managed block inside `.github/CODEOWNERS`.
pub const CODEOWNERS_BLOCK_END: &str = "# fabrica:codeowners:end";

/// Maximum states permitted in any equivalence-class DFA before failing closed to
/// [`ParityDiagnostic::IndeterminateCoverage`].
const MAX_DFA_STATES: usize = 4096;

/// Severity of a governance parity or syntax diagnostic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GovernanceSeverity {
    Warning,
    Error,
}

/// Errors produced when validating a `CODEOWNERS` owner handle.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum OwnerValidationError {
    #[error("CODEOWNERS owner must not be empty")]
    Empty,
    #[error(
        "GitHub App [bot] login '{owner}' is not valid in CODEOWNERS; use a human @username or @org/team"
    )]
    BotOwner { owner: String },
    #[error(
        "malformed CODEOWNERS owner '{owner}'; expected a GitHub @username or @org/team handle"
    )]
    MalformedOwner { owner: String },
}

/// Validates a human `CODEOWNERS` owner token (`@username` or `@org/team`) and returns its
/// trimmed canonical representation.
pub fn validate_codeowners_owner(raw: &str) -> Result<String, OwnerValidationError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(OwnerValidationError::Empty);
    }
    if is_bot_owner_token(trimmed) {
        return Err(OwnerValidationError::BotOwner {
            owner: trimmed.to_string(),
        });
    }
    if !is_valid_human_owner_token(trimmed) {
        return Err(OwnerValidationError::MalformedOwner {
            owner: trimmed.to_string(),
        });
    }
    Ok(trimmed.to_string())
}

fn is_bot_owner_token(token: &str) -> bool {
    let stripped = token.strip_prefix('@').unwrap_or(token);
    if is_bot_login(stripped) {
        return true;
    }
    stripped.to_ascii_lowercase().contains("[bot]")
}

fn is_valid_github_account_slug(slug: &str) -> bool {
    if slug.is_empty() || slug.len() > 39 {
        return false;
    }
    if slug.starts_with('-') || slug.ends_with('-') || slug.contains("--") {
        return false;
    }
    slug.bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn is_valid_github_team_slug(slug: &str) -> bool {
    if slug.is_empty() || slug.len() > 100 {
        return false;
    }
    if slug.starts_with('-') || slug.ends_with('-') {
        return false;
    }
    slug.bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn is_valid_human_owner_token(token: &str) -> bool {
    let Some(rest) = token.strip_prefix('@') else {
        return false;
    };
    if rest.is_empty() || rest.contains(char::is_whitespace) {
        return false;
    }
    let mut parts = rest.split('/');
    let Some(first) = parts.next() else {
        return false;
    };
    match (parts.next(), parts.next()) {
        (None, None) => is_valid_github_account_slug(first),
        (Some(team), None) => {
            is_valid_github_account_slug(first) && is_valid_github_team_slug(team)
        }
        _ => false,
    }
}

/// Syntax or policy anomaly discovered while parsing a `CODEOWNERS` file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CodeownersSyntaxAnomaly {
    BotOwner {
        line: usize,
        owner: String,
    },
    MalformedOwner {
        line: usize,
        owner: String,
    },
    UnsupportedPatternSyntax {
        line: usize,
        pattern: String,
        reason: String,
    },
    CatchAllRule {
        line: usize,
        pattern: String,
    },
}

impl CodeownersSyntaxAnomaly {
    pub const fn severity(&self) -> GovernanceSeverity {
        match self {
            Self::CatchAllRule { .. } => GovernanceSeverity::Warning,
            Self::BotOwner { .. }
            | Self::MalformedOwner { .. }
            | Self::UnsupportedPatternSyntax { .. } => GovernanceSeverity::Error,
        }
    }
}

impl fmt::Display for CodeownersSyntaxAnomaly {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BotOwner { line, owner } => write!(
                f,
                "line {line}: invalid [bot] owner '{owner}' in CODEOWNERS (use a human @username or @org/team)"
            ),
            Self::MalformedOwner { line, owner } => write!(
                f,
                "line {line}: malformed owner token '{owner}' in CODEOWNERS (expected @username or @org/team)"
            ),
            Self::UnsupportedPatternSyntax {
                line,
                pattern,
                reason,
            } => write!(
                f,
                "line {line}: unsupported CODEOWNERS pattern syntax '{pattern}': {reason}"
            ),
            Self::CatchAllRule { line, pattern } => write!(
                f,
                "line {line}: catch-all owned CODEOWNERS rule '{pattern}' blocks autonomous [bot] peer review"
            ),
        }
    }
}

/// A single parsed rule line in `.github/CODEOWNERS`, preserving file order and empty-owner
/// un-owning resets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodeownersRule {
    /// 1-based line number in the source file.
    pub line: usize,
    /// Raw pattern token as written (preserving escapes).
    pub raw_pattern: String,
    /// Unescaped pattern string (e.g. `\ ` decoded to `' '`, `\#` decoded to `'#'`).
    pub pattern: String,
    /// All owner tokens present on the line before filtering invalid/bot tokens.
    pub raw_owners: Vec<String>,
    /// Validated human owner tokens (`@username` or `@org/team`) on the line.
    pub owners: Vec<String>,
    /// True when the rule matches a catch-all pattern (`*`, `/*`, `/**`, `**`, `**/*`).
    pub is_catch_all: bool,
    /// True when the rule explicitly declares zero owner tokens (an un-owning reset).
    pub is_unowning_reset: bool,
    /// True when the pattern contains syntax unsupported by GitHub `CODEOWNERS`
    /// (`!` negation, `[...]` ranges, `{...}` braces, trailing backslash).
    pub has_unsupported_syntax: bool,
}

impl CodeownersRule {
    /// Returns `true` when this rule confers effective human ownership (at least one valid
    /// human owner and no unsupported pattern syntax).
    pub fn grants_ownership(&self) -> bool {
        !self.has_unsupported_syntax && !self.owners.is_empty()
    }
}

/// Result of parsing a `.github/CODEOWNERS` document.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodeownersFile {
    pub rules: Vec<CodeownersRule>,
    pub anomalies: Vec<CodeownersSyntaxAnomaly>,
}

/// Outcome of evaluating a single repo-relative file path against a [`CodeownersFile`] under
/// last-match-wins semantics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PathOwnershipResult {
    /// Normalized repo-relative file path.
    pub path: String,
    /// Effective human owners for the path (empty if unowned).
    pub owners: Vec<String>,
    /// 1-based line number of the winning (last-matching) rule, if any.
    pub matched_line: Option<usize>,
    /// Pattern of the winning rule, if any.
    pub matched_pattern: Option<String>,
    /// True when an earlier owned rule matched the path before a later ownerless reset
    /// cleared ownership.
    pub overridden_by_reset: bool,
}

impl PathOwnershipResult {
    pub fn is_owned(&self) -> bool {
        !self.owners.is_empty()
    }
}

struct TokenizedLine {
    raw_pattern: String,
    pattern: String,
    raw_owners: Vec<String>,
    syntax_errors: Vec<String>,
}

fn tokenize_codeowners_line(line: &str) -> Option<TokenizedLine> {
    let trimmed_start = line.trim_start_matches([' ', '\t']);
    if trimmed_start.is_empty() || trimmed_start.starts_with('#') {
        return None;
    }

    let mut raw_pattern = String::new();
    let mut pattern = String::new();
    let mut syntax_errors = Vec::new();
    let mut chars = trimmed_start.char_indices().peekable();
    let mut rest_start = trimmed_start.len();
    let mut has_bracket = false;
    let mut has_brace = false;

    while let Some((idx, ch)) = chars.next() {
        if ch == ' ' || ch == '\t' {
            rest_start = idx;
            break;
        }
        if ch == '\\' {
            raw_pattern.push(ch);
            if let Some((_, next_ch)) = chars.next() {
                raw_pattern.push(next_ch);
                pattern.push(next_ch);
                if next_ch == '/' {
                    syntax_errors.push(
                        "escaped path separator '\\/' is not valid in CODEOWNERS patterns".into(),
                    );
                }
            } else {
                syntax_errors.push("trailing unescaped backslash '\\' at end of pattern".into());
            }
            continue;
        }
        if idx == 0 && ch == '!' {
            syntax_errors.push(
                "negation ('!') is not supported in GitHub CODEOWNERS; use explicit positive rules or empty-owner resets"
                    .into(),
            );
        }
        if (ch == '[' || ch == ']') && !has_bracket {
            has_bracket = true;
            syntax_errors
                .push("character classes ('[...]') are not supported in GitHub CODEOWNERS".into());
        }
        if (ch == '{' || ch == '}') && !has_brace {
            has_brace = true;
            syntax_errors
                .push("brace expansion ('{...}') is not supported in GitHub CODEOWNERS".into());
        }
        raw_pattern.push(ch);
        pattern.push(ch);
    }

    let rest = &trimmed_start[rest_start..];
    let mut raw_owners = Vec::new();
    for token in rest.split([' ', '\t']).filter(|t| !t.is_empty()) {
        if token.starts_with('#') {
            break;
        }
        raw_owners.push(token.to_string());
    }

    Some(TokenizedLine {
        raw_pattern,
        pattern,
        raw_owners,
        syntax_errors,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PatternAtom {
    Slash,
    Literal(char),
    Star,
    Question,
}

fn parse_codeowners_atoms(raw_pattern: &str) -> Option<Vec<PatternAtom>> {
    if raw_pattern.is_empty() {
        return None;
    }
    let mut atoms = Vec::with_capacity(raw_pattern.len());
    let mut chars = raw_pattern.char_indices();
    while let Some((idx, ch)) = chars.next() {
        match ch {
            '\\' => {
                let (_, next_ch) = chars.next()?;
                if next_ch == '/' {
                    return None;
                }
                atoms.push(PatternAtom::Literal(next_ch));
            }
            '/' => atoms.push(PatternAtom::Slash),
            '*' => atoms.push(PatternAtom::Star),
            '?' => atoms.push(PatternAtom::Question),
            '!' if idx == 0 => return None,
            '[' | ']' | '{' | '}' => return None,
            _ => atoms.push(PatternAtom::Literal(ch)),
        }
    }
    if atoms.is_empty() { None } else { Some(atoms) }
}

fn is_catch_all_atoms(atoms: &[PatternAtom]) -> bool {
    use PatternAtom::{Slash, Star};
    matches!(
        atoms,
        [Star]
            | [Slash | Star, Star]
            | [Slash, Star, Star]
            | [Star, Star, Slash]
            | [Star, Star, Slash, Star]
            | [Slash, Star, Star, Slash]
            | [Slash, Star, Star, Slash, Star]
    )
}

fn is_catch_all_raw_pattern(raw_pattern: &str) -> bool {
    parse_codeowners_atoms(raw_pattern).is_some_and(|atoms| is_catch_all_atoms(&atoms))
}

impl CodeownersFile {
    /// Parses `.github/CODEOWNERS` content purely in memory, stripping comments and blank lines,
    /// handling inline comments and backslash-escaped spaces, preserving empty-owner un-owning
    /// resets in file order, and recording syntax/policy anomalies.
    pub fn parse(content: &str) -> Self {
        let mut rules = Vec::new();
        let mut anomalies = Vec::new();

        for (idx, raw_line) in content.lines().enumerate() {
            let line_no = idx + 1;
            let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
            let Some(tok) = tokenize_codeowners_line(line) else {
                continue;
            };

            let has_unsupported_syntax = !tok.syntax_errors.is_empty();
            for reason in tok.syntax_errors {
                anomalies.push(CodeownersSyntaxAnomaly::UnsupportedPatternSyntax {
                    line: line_no,
                    pattern: tok.raw_pattern.clone(),
                    reason,
                });
            }

            let mut valid_owners = Vec::new();
            for owner in &tok.raw_owners {
                match validate_codeowners_owner(owner) {
                    Ok(valid) => valid_owners.push(valid),
                    Err(OwnerValidationError::BotOwner { owner }) => {
                        anomalies.push(CodeownersSyntaxAnomaly::BotOwner {
                            line: line_no,
                            owner,
                        });
                    }
                    Err(
                        OwnerValidationError::MalformedOwner { .. } | OwnerValidationError::Empty,
                    ) => {
                        anomalies.push(CodeownersSyntaxAnomaly::MalformedOwner {
                            line: line_no,
                            owner: owner.clone(),
                        });
                    }
                }
            }

            let is_unowning_reset = tok.raw_owners.is_empty();
            let is_catch_all =
                !has_unsupported_syntax && is_catch_all_raw_pattern(&tok.raw_pattern);
            if is_catch_all && !tok.raw_owners.is_empty() {
                anomalies.push(CodeownersSyntaxAnomaly::CatchAllRule {
                    line: line_no,
                    pattern: tok.raw_pattern.clone(),
                });
            }

            rules.push(CodeownersRule {
                line: line_no,
                raw_pattern: tok.raw_pattern,
                pattern: tok.pattern,
                raw_owners: tok.raw_owners,
                owners: valid_owners,
                is_catch_all,
                is_unowning_reset,
                has_unsupported_syntax,
            });
        }

        Self { rules, anomalies }
    }

    /// Evaluates effective ownership of a single repo-relative file path under last-match-wins
    /// `CODEOWNERS` semantics.
    pub fn evaluate_path(&self, repo_path: &str) -> PathOwnershipResult {
        let normalized = normalize_repo_path(repo_path);
        let mut seen_owned = false;
        let mut winning_rule: Option<&CodeownersRule> = None;

        if !normalized.is_empty() {
            for rule in &self.rules {
                if rule.has_unsupported_syntax {
                    continue;
                }
                if codeowners_pattern_matches_path(&rule.raw_pattern, &normalized) {
                    if rule.grants_ownership() {
                        seen_owned = true;
                    }
                    winning_rule = Some(rule);
                }
            }
        }

        match winning_rule {
            Some(rule) if rule.grants_ownership() => PathOwnershipResult {
                path: normalized,
                owners: rule.owners.clone(),
                matched_line: Some(rule.line),
                matched_pattern: Some(rule.raw_pattern.clone()),
                overridden_by_reset: false,
            },
            Some(rule) => PathOwnershipResult {
                path: normalized,
                owners: Vec::new(),
                matched_line: Some(rule.line),
                matched_pattern: Some(rule.raw_pattern.clone()),
                overridden_by_reset: seen_owned,
            },
            None => PathOwnershipResult {
                path: normalized,
                owners: Vec::new(),
                matched_line: None,
                matched_pattern: None,
                overridden_by_reset: false,
            },
        }
    }
}

/// Normalizes a repo-relative path identically to [`crate::completion::evaluate_human_merge_gate`].
fn normalize_repo_path(path: &str) -> String {
    let replaced = path.trim().replace('\\', "/");
    let mut trimmed = replaced.as_str();
    while let Some(rest) = trimmed.strip_prefix("./") {
        trimmed = rest;
    }
    trimmed.trim_start_matches('/').to_string()
}

/// Escapes spaces and `#` characters for emission inside a `.github/CODEOWNERS` pattern token.
pub fn escape_codeowners_pattern(pattern: &str) -> String {
    let mut out = String::with_capacity(pattern.len());
    for ch in pattern.chars() {
        match ch {
            ' ' | '#' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}

/// Errors produced when translating a `merge.require_human_paths` `globset` pattern into a
/// canonical `.github/CODEOWNERS` pattern.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum PatternTranslationError {
    #[error("reserved path pattern must not be empty")]
    EmptyPattern,
    #[error(
        "pattern '{pattern}' contains unrepresentable CODEOWNERS character ({reason}); remove line breaks, tabs, and control characters"
    )]
    UnrepresentableCharacter { pattern: String, reason: String },
    #[error(
        "pattern '{pattern}' uses '!' negation, which is unsupported in GitHub CODEOWNERS; expand into explicit positive patterns"
    )]
    NegationUnsupported { pattern: String },
    #[error(
        "pattern '{pattern}' uses '{{...}}' brace expansion, which is unsupported in GitHub CODEOWNERS; expand into separate explicit rules"
    )]
    BraceExpansionUnsupported { pattern: String },
    #[error(
        "pattern '{pattern}' uses '[...]' character classes, which are unsupported in GitHub CODEOWNERS; expand into explicit rules"
    )]
    CharacterClassUnsupported { pattern: String },
    #[error(
        "pattern '{pattern}' uses '?' wildcard, which differs semantically between globset and GitHub CODEOWNERS; expand into explicit rules"
    )]
    QuestionMarkUnsupported { pattern: String },
    #[error(
        "catch-all pattern '{pattern}' cannot be auto-translated into CODEOWNERS because global ownership blocks autonomous [bot] peer review"
    )]
    CatchAllUnsupported { pattern: String },
    #[error(
        "pattern '{pattern}' cannot be deterministically translated to GitHub CODEOWNERS; simplify or expand into explicit path rules"
    )]
    UnsupportedGlobForm { pattern: String },
}

fn check_representable_codeowners_chars(raw_pattern: &str) -> Result<(), PatternTranslationError> {
    for ch in raw_pattern.chars() {
        match ch {
            '\n' | '\r' => {
                return Err(PatternTranslationError::UnrepresentableCharacter {
                    pattern: raw_pattern.to_string(),
                    reason: "embedded line break (CR/LF)".to_string(),
                });
            }
            '\t' => {
                return Err(PatternTranslationError::UnrepresentableCharacter {
                    pattern: raw_pattern.to_string(),
                    reason: "embedded tab character".to_string(),
                });
            }
            c if c.is_control() => {
                return Err(PatternTranslationError::UnrepresentableCharacter {
                    pattern: raw_pattern.to_string(),
                    reason: format!("control character U+{:04X}", c as u32),
                });
            }
            c if c.is_whitespace() && c != ' ' => {
                return Err(PatternTranslationError::UnrepresentableCharacter {
                    pattern: raw_pattern.to_string(),
                    reason: format!("non-space whitespace character U+{:04X}", c as u32),
                });
            }
            _ => {}
        }
    }
    Ok(())
}

/// Deterministically translates a `merge.require_human_paths` (`globset` with
/// `literal_separator(false)`) pattern into its canonical `.github/CODEOWNERS` form per
/// ADR 0021 Section 1.
pub fn translate_glob_to_codeowners(raw_pattern: &str) -> Result<String, PatternTranslationError> {
    check_representable_codeowners_chars(raw_pattern)?;

    let trimmed = raw_pattern.trim();
    if trimmed.is_empty() {
        return Err(PatternTranslationError::EmptyPattern);
    }
    if trimmed.starts_with('!') {
        return Err(PatternTranslationError::NegationUnsupported {
            pattern: trimmed.to_string(),
        });
    }
    if trimmed.contains('{') || trimmed.contains('}') {
        return Err(PatternTranslationError::BraceExpansionUnsupported {
            pattern: trimmed.to_string(),
        });
    }
    if trimmed.contains('[') || trimmed.contains(']') {
        return Err(PatternTranslationError::CharacterClassUnsupported {
            pattern: trimmed.to_string(),
        });
    }
    if trimmed.contains('?') {
        return Err(PatternTranslationError::QuestionMarkUnsupported {
            pattern: trimmed.to_string(),
        });
    }

    let normalized = normalize_repo_path(trimmed);
    if normalized.is_empty() {
        return Err(PatternTranslationError::EmptyPattern);
    }

    let translated = match parse_globset_pattern(&normalized) {
        ParsedPattern::Decidable(DecidablePattern::All) => {
            return Err(PatternTranslationError::CatchAllUnsupported {
                pattern: trimmed.to_string(),
            });
        }
        ParsedPattern::Decidable(DecidablePattern::ExactFile(segs)) => {
            format!("/{}", segs.join("/"))
        }
        ParsedPattern::Decidable(DecidablePattern::RootDirRecursive(prefix)) => {
            format!("/{}/", prefix.join("/"))
        }
        ParsedPattern::Decidable(DecidablePattern::AnyDepthExact(suffix)) => {
            format!("**/{}", suffix.join("/"))
        }
        ParsedPattern::Decidable(DecidablePattern::AnyDepthDir(segs)) => {
            format!("**/{}/", segs.join("/"))
        }
        ParsedPattern::Decidable(DecidablePattern::AnyDepthBasenameSuffix { suffix }) => {
            format!("*{suffix}")
        }
        ParsedPattern::Decidable(DecidablePattern::RootDirRecursiveBasenameSuffix {
            dir,
            suffix,
        }) => {
            format!("/{}/**/*{suffix}", dir.join("/"))
        }
        ParsedPattern::Decidable(
            DecidablePattern::RootPathOrDir(_)
            | DecidablePattern::RootDirSingleLevel(_)
            | DecidablePattern::AnyDepthPathOrDir(_)
            | DecidablePattern::AnyDepthBasenamePrefix { .. }
            | DecidablePattern::RootDirSingleLevelBasenameSuffix { .. },
        )
        | ParsedPattern::Indeterminate => {
            return Err(PatternTranslationError::UnsupportedGlobForm {
                pattern: trimmed.to_string(),
            });
        }
    };

    Ok(escape_codeowners_pattern(&translated))
}

/// Errors produced when rendering or syncing the managed `# fabrica:codeowners:start`/`end`
/// block inside `.github/CODEOWNERS`.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum CodeownersBlockError {
    #[error(
        "at least one human CODEOWNERS owner (@username or @org/team) is required; Fabrica never invents placeholder owners"
    )]
    EmptyOwners,
    #[error(transparent)]
    InvalidOwner(#[from] OwnerValidationError),
    #[error(transparent)]
    PatternTranslation(#[from] PatternTranslationError),
    #[error(
        "cannot sync managed block: missing '{CODEOWNERS_BLOCK_START}' / '{CODEOWNERS_BLOCK_END}' markers in existing .github/CODEOWNERS"
    )]
    MissingMarkers,
    #[error(
        "cannot sync managed block: duplicate '{CODEOWNERS_BLOCK_START}' or '{CODEOWNERS_BLOCK_END}' markers found in .github/CODEOWNERS"
    )]
    DuplicateMarkers,
    #[error(
        "cannot sync managed block: '{CODEOWNERS_BLOCK_END}' appears before '{CODEOWNERS_BLOCK_START}' in .github/CODEOWNERS"
    )]
    InvalidMarkerOrder,
}

fn validate_and_dedup_owners(owners: &[String]) -> Result<Vec<String>, CodeownersBlockError> {
    if owners.is_empty() {
        return Err(CodeownersBlockError::EmptyOwners);
    }
    let mut seen = BTreeSet::new();
    let mut validated = Vec::with_capacity(owners.len());
    for raw in owners {
        let valid = validate_codeowners_owner(raw)?;
        let key = valid.to_ascii_lowercase();
        if seen.insert(key) {
            validated.push(valid);
        }
    }
    Ok(validated)
}

fn build_managed_block_lines(
    require_human_paths: &[String],
    owners: &[String],
) -> Result<Vec<String>, CodeownersBlockError> {
    let valid_owners = validate_and_dedup_owners(owners)?;
    let owner_list = valid_owners.join(" ");

    let mut translated_patterns = Vec::new();
    let mut seen_patterns = BTreeSet::new();
    for raw in require_human_paths {
        let translated = translate_glob_to_codeowners(raw)?;
        if seen_patterns.insert(translated.clone()) {
            translated_patterns.push(translated);
        }
    }

    let self_pattern = format!("/{CODEOWNERS_CANONICAL_PATH}");
    if seen_patterns.insert(self_pattern.clone()) {
        // Place self-protection cleanly alongside other `/.github/` entries when present.
        let insert_idx = translated_patterns
            .iter()
            .position(|p| p.starts_with("/.github/"))
            .unwrap_or(translated_patterns.len());
        translated_patterns.insert(insert_idx, self_pattern);
    }

    let mut lines = Vec::with_capacity(translated_patterns.len() + 4);
    lines.push(CODEOWNERS_BLOCK_START.to_string());
    lines.push(
        "# Managed by `fabrica init` — mirrors merge.require_human_paths in .fabrica/config.yml."
            .to_string(),
    );
    lines.push(
        "# Do NOT add a catch-all `*` rule here; global ownership blocks autonomous [bot] peer review."
            .to_string(),
    );
    for pat in translated_patterns {
        lines.push(format!("{pat} {owner_list}"));
    }
    lines.push(CODEOWNERS_BLOCK_END.to_string());
    Ok(lines)
}

/// Renders a standalone `# fabrica:codeowners:start`..`# fabrica:codeowners:end` managed
/// `.github/CODEOWNERS` document (terminated by `\n`) covering `require_human_paths` plus
/// mandatory `/.github/CODEOWNERS` self-protection.
pub fn render_managed_codeowners_block(
    require_human_paths: &[String],
    owners: &[String],
) -> Result<String, CodeownersBlockError> {
    let lines = build_managed_block_lines(require_human_paths, owners)?;
    let mut out = lines.join("\n");
    out.push('\n');
    Ok(out)
}

/// Surgically replaces only the `# fabrica:codeowners:start`..`# fabrica:codeowners:end` block
/// inside `existing`, preserving all surrounding custom rules, comments, whitespace, and line
/// endings byte-for-byte. Fails cleanly without clobbering if markers are missing, duplicated,
/// or out of order.
pub fn sync_managed_codeowners_block(
    existing: &str,
    require_human_paths: &[String],
    owners: &[String],
) -> Result<String, CodeownersBlockError> {
    let lines = build_managed_block_lines(require_human_paths, owners)?;

    let mut start_matches: Vec<(usize, &str)> = Vec::new();
    let mut end_matches: Vec<(usize, usize)> = Vec::new();

    let mut offset = 0usize;
    for chunk in existing.split_inclusive('\n') {
        let (content, eol) = if let Some(stripped) = chunk.strip_suffix("\r\n") {
            (stripped, "\r\n")
        } else if let Some(stripped) = chunk.strip_suffix('\n') {
            (stripped, "\n")
        } else {
            (chunk, "")
        };
        let trimmed = content.trim();
        if trimmed == CODEOWNERS_BLOCK_START {
            start_matches.push((offset, eol));
        } else if trimmed == CODEOWNERS_BLOCK_END {
            end_matches.push((offset, offset + content.len()));
        }
        offset += chunk.len();
    }

    if start_matches.is_empty() || end_matches.is_empty() {
        return Err(CodeownersBlockError::MissingMarkers);
    }
    if start_matches.len() > 1 || end_matches.len() > 1 {
        return Err(CodeownersBlockError::DuplicateMarkers);
    }

    let (start_byte, start_eol) = start_matches[0];
    let (end_line_start, end_content_end) = end_matches[0];
    if end_line_start <= start_byte {
        return Err(CodeownersBlockError::InvalidMarkerOrder);
    }

    let newline = if start_eol == "\r\n" { "\r\n" } else { "\n" };
    let replacement = lines.join(newline);

    let mut out =
        String::with_capacity(start_byte + replacement.len() + (existing.len() - end_content_end));
    out.push_str(&existing[..start_byte]);
    out.push_str(&replacement);
    out.push_str(&existing[end_content_end..]);
    Ok(out)
}

/// Returns any lower-precedence shadowed `CODEOWNERS` files (`CODEOWNERS`, `docs/CODEOWNERS`)
/// present in `repo_paths`, sorted deterministically.
pub fn find_shadowed_codeowners_files(repo_paths: &[String]) -> Vec<String> {
    let mut found = BTreeSet::new();
    for raw in repo_paths {
        let normalized = normalize_repo_path(raw);
        if CODEOWNERS_SHADOWED_PATHS
            .iter()
            .any(|shadowed| normalized == *shadowed)
        {
            found.insert(normalized);
        }
    }
    found.into_iter().collect()
}

/// A tracked reserved file that evaluated as unowned under last-match-wins `CODEOWNERS` rules.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UncoveredTrackedFile {
    pub path: String,
    pub override_line: Option<usize>,
    pub override_pattern: Option<String>,
}

/// Output of corroborating tracked repository paths against `CODEOWNERS`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackedFileCorroboration {
    /// Sorted tracked paths matched by `merge.require_human_paths ∪ {.github/CODEOWNERS}`.
    pub matched_reserved_files: Vec<String>,
    /// Subset of `matched_reserved_files` that evaluated as unowned under last-match-wins.
    pub uncovered_files: Vec<UncoveredTrackedFile>,
    /// Any shadowed `CODEOWNERS` / `docs/CODEOWNERS` files discovered in `tracked_files`.
    pub shadowed_codeowners_files: Vec<String>,
}

/// Evaluates `tracked_files` (e.g. from `git ls-files` or `git ls-tree`) against
/// [`evaluate_human_merge_gate`]'s `globset` matcher for
/// `require_human_paths ∪ {.github/CODEOWNERS}` and checks each matched file under
/// last-match-wins `CODEOWNERS` evaluation.
pub fn corroborate_tracked_files(
    codeowners: &CodeownersFile,
    require_human_paths: &[String],
    tracked_files: &[String],
) -> TrackedFileCorroboration {
    let mut effective_patterns = Vec::with_capacity(require_human_paths.len() + 1);
    effective_patterns.extend(require_human_paths.iter().cloned());
    effective_patterns.push(CODEOWNERS_CANONICAL_PATH.to_string());

    let gate = evaluate_human_merge_gate(tracked_files, &effective_patterns, &[], &[]);
    let mut uncovered_files = Vec::new();
    for path in &gate.matched_paths {
        let ownership = codeowners.evaluate_path(path);
        if !ownership.is_owned() {
            uncovered_files.push(UncoveredTrackedFile {
                path: path.clone(),
                override_line: ownership
                    .overridden_by_reset
                    .then_some(ownership.matched_line)
                    .flatten(),
                override_pattern: ownership
                    .overridden_by_reset
                    .then_some(ownership.matched_pattern)
                    .flatten(),
            });
        }
    }

    TrackedFileCorroboration {
        matched_reserved_files: gate.matched_paths,
        uncovered_files,
        shadowed_codeowners_files: find_shadowed_codeowners_files(tracked_files),
    }
}

/// Structured diagnostic emitted by [`verify_codeowners_parity`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ParityDiagnostic {
    SyntaxAnomaly {
        anomaly: CodeownersSyntaxAnomaly,
    },
    MissingSelfProtection {
        reason: String,
    },
    MissingConfigSelfProtection,
    ShadowedCodeownersFile {
        path: String,
    },
    UncoveredReservedPath {
        reserved_pattern: String,
        witness_path: Option<String>,
    },
    UncoveredByOverride {
        reserved_pattern: String,
        override_line: usize,
        override_pattern: String,
        witness_path: Option<String>,
    },
    IndeterminateCoverage {
        reserved_pattern: String,
        triggering_patterns: Vec<String>,
        reason: String,
    },
    UncoveredTrackedFile {
        path: String,
        override_line: Option<usize>,
        override_pattern: Option<String>,
    },
}

impl ParityDiagnostic {
    pub const fn severity(&self) -> GovernanceSeverity {
        match self {
            Self::SyntaxAnomaly { anomaly } => anomaly.severity(),
            Self::MissingSelfProtection { .. }
            | Self::MissingConfigSelfProtection
            | Self::ShadowedCodeownersFile { .. }
            | Self::UncoveredReservedPath { .. }
            | Self::UncoveredByOverride { .. }
            | Self::IndeterminateCoverage { .. }
            | Self::UncoveredTrackedFile { .. } => GovernanceSeverity::Error,
        }
    }
}

impl fmt::Display for ParityDiagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SyntaxAnomaly { anomaly } => write!(f, "{anomaly}"),
            Self::MissingSelfProtection { reason } => write!(
                f,
                "missing /.github/CODEOWNERS self-protection in .github/CODEOWNERS: {reason}"
            ),
            Self::MissingConfigSelfProtection => write!(
                f,
                "merge.require_human_paths in .fabrica/config.yml does not cover '{CODEOWNERS_CANONICAL_PATH}'; add '{CODEOWNERS_CANONICAL_PATH}' for self-protection"
            ),
            Self::ShadowedCodeownersFile { path } => write!(
                f,
                "shadowed duplicate CODEOWNERS file '{path}' detected; remove it and keep only '{CODEOWNERS_CANONICAL_PATH}'"
            ),
            Self::UncoveredReservedPath {
                reserved_pattern,
                witness_path,
            } => match witness_path {
                Some(witness) => write!(
                    f,
                    "reserved pattern '{reserved_pattern}' is not fully covered by .github/CODEOWNERS (e.g. '{witness}')"
                ),
                None => write!(
                    f,
                    "reserved pattern '{reserved_pattern}' is not fully covered by .github/CODEOWNERS"
                ),
            },
            Self::UncoveredByOverride {
                reserved_pattern,
                override_line,
                override_pattern,
                witness_path,
            } => match witness_path {
                Some(witness) => write!(
                    f,
                    "reserved pattern '{reserved_pattern}' is un-owned by later ownerless override '{override_pattern}' on line {override_line} (e.g. '{witness}')"
                ),
                None => write!(
                    f,
                    "reserved pattern '{reserved_pattern}' is un-owned by later ownerless override '{override_pattern}' on line {override_line}"
                ),
            },
            Self::IndeterminateCoverage {
                reserved_pattern,
                triggering_patterns,
                reason,
            } => {
                if triggering_patterns.is_empty() {
                    write!(
                        f,
                        "indeterminate CODEOWNERS coverage for reserved pattern '{reserved_pattern}': {reason}"
                    )
                } else {
                    write!(
                        f,
                        "indeterminate CODEOWNERS coverage for reserved pattern '{reserved_pattern}' (involving {}): {reason}",
                        triggering_patterns.join(", ")
                    )
                }
            }
            Self::UncoveredTrackedFile {
                path,
                override_line,
                override_pattern,
            } => match (override_line, override_pattern) {
                (Some(line), Some(pat)) => write!(
                    f,
                    "tracked reserved file '{path}' is un-owned in .github/CODEOWNERS due to ownerless override '{pat}' on line {line}"
                ),
                _ => write!(
                    f,
                    "tracked reserved file '{path}' is not owned by any rule in .github/CODEOWNERS"
                ),
            },
        }
    }
}

/// Full local syntactic/structural parity report for `.github/CODEOWNERS` against
/// `merge.require_human_paths ∪ {.github/CODEOWNERS}`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodeownersParityReport {
    pub diagnostics: Vec<ParityDiagnostic>,
    /// Number of tracked reserved files corroborated when a tracked-file list was provided.
    pub corroborated_reserved_files: usize,
}

impl CodeownersParityReport {
    pub fn errors(&self) -> impl Iterator<Item = &ParityDiagnostic> {
        self.diagnostics
            .iter()
            .filter(|d| d.severity() == GovernanceSeverity::Error)
    }

    pub fn warnings(&self) -> impl Iterator<Item = &ParityDiagnostic> {
        self.diagnostics
            .iter()
            .filter(|d| d.severity() == GovernanceSeverity::Warning)
    }

    pub fn has_errors(&self) -> bool {
        self.errors().next().is_some()
    }

    pub fn has_warnings(&self) -> bool {
        self.warnings().next().is_some()
    }

    /// Returns `true` when structural parity succeeded with zero errors (warnings such as
    /// catch-all rules may still be present and should be inspected via [`Self::warnings`]).
    pub fn is_structurally_covered(&self) -> bool {
        !self.has_errors()
    }
}

/// Verifies local syntactic and structural parity between `codeowners` and
/// `require_human_paths ∪ {.github/CODEOWNERS}` under last-match-wins semantics.
///
/// - When `tracked_files` is `Some`, also corroborates every tracked reserved file via
///   [`corroborate_tracked_files`] and checks for shadowed `CODEOWNERS` / `docs/CODEOWNERS`.
/// - Additional shadowed paths (e.g. detected via GitHub API when local Git trees are
///   unavailable) may also be supplied in `extra_shadowed_files`.
pub fn verify_codeowners_parity(
    codeowners: &CodeownersFile,
    require_human_paths: &[String],
    tracked_files: Option<&[String]>,
    extra_shadowed_files: &[String],
) -> CodeownersParityReport {
    let mut diagnostics = Vec::new();

    for anomaly in &codeowners.anomalies {
        diagnostics.push(ParityDiagnostic::SyntaxAnomaly {
            anomaly: anomaly.clone(),
        });
    }

    let mut shadowed_set = BTreeSet::new();
    for path in extra_shadowed_files {
        let norm = normalize_repo_path(path);
        if CODEOWNERS_SHADOWED_PATHS.iter().any(|s| norm == *s) {
            shadowed_set.insert(norm);
        }
    }

    let mut corroborated_reserved_files = 0usize;
    let mut tracked_uncovered_diags = Vec::new();
    if let Some(files) = tracked_files {
        let corr = corroborate_tracked_files(codeowners, require_human_paths, files);
        corroborated_reserved_files = corr.matched_reserved_files.len();
        for shadowed in corr.shadowed_codeowners_files {
            shadowed_set.insert(shadowed);
        }
        for uncovered in corr.uncovered_files {
            tracked_uncovered_diags.push(ParityDiagnostic::UncoveredTrackedFile {
                path: uncovered.path,
                override_line: uncovered.override_line,
                override_pattern: uncovered.override_pattern,
            });
        }
    }

    for path in shadowed_set {
        diagnostics.push(ParityDiagnostic::ShadowedCodeownersFile { path });
    }

    // Check whether merge.require_human_paths itself covers .github/CODEOWNERS (ADR 0021).
    let config_gate = evaluate_human_merge_gate(
        &[CODEOWNERS_CANONICAL_PATH.to_string()],
        require_human_paths,
        &[],
        &[],
    );
    if !config_gate.requires_human_merge {
        diagnostics.push(ParityDiagnostic::MissingConfigSelfProtection);
    }

    // Pre-parse CODEOWNERS rules into the decidable AST.
    let parsed_rules: Vec<ParsedCodeownersRule<'_>> = codeowners
        .rules
        .iter()
        .map(ParsedCodeownersRule::from_rule)
        .collect();

    // Verify self-protection for .github/CODEOWNERS first.
    let self_outcome = verify_single_reserved_pattern(CODEOWNERS_CANONICAL_PATH, &parsed_rules);
    match &self_outcome {
        SinglePatternOutcome::Covered => {}
        SinglePatternOutcome::Uncovered { .. } => {
            diagnostics.push(ParityDiagnostic::MissingSelfProtection {
                reason: "no owned rule covers '/.github/CODEOWNERS'".to_string(),
            });
        }
        SinglePatternOutcome::Overridden {
            overrides,
            also_uncovered_witness: _,
        } => {
            let summary = overrides
                .iter()
                .map(|ov| format!("'{}' (line {})", ov.pattern, ov.line))
                .collect::<Vec<_>>()
                .join(", ");
            diagnostics.push(ParityDiagnostic::MissingSelfProtection {
                reason: format!("un-owned by later ownerless override {summary}"),
            });
        }
        SinglePatternOutcome::Indeterminate {
            triggering_patterns,
            reason,
        } => {
            diagnostics.push(ParityDiagnostic::IndeterminateCoverage {
                reserved_pattern: CODEOWNERS_CANONICAL_PATH.to_string(),
                triggering_patterns: triggering_patterns.clone(),
                reason: reason.clone(),
            });
        }
    }

    // Verify every reserved pattern in merge.require_human_paths.
    let mut seen_reserved = BTreeSet::new();
    for raw_pattern in require_human_paths {
        let normalized = normalize_repo_path(raw_pattern);
        if normalized.is_empty() || !seen_reserved.insert(normalized.clone()) {
            continue;
        }

        let outcome = if normalized == CODEOWNERS_CANONICAL_PATH {
            self_outcome.clone()
        } else {
            verify_single_reserved_pattern(&normalized, &parsed_rules)
        };

        match outcome {
            SinglePatternOutcome::Covered => {}
            SinglePatternOutcome::Uncovered { witness } => {
                // Avoid emitting a redundant UncoveredReservedPath when MissingSelfProtection
                // already explained that .github/CODEOWNERS has no owned rule.
                if normalized != CODEOWNERS_CANONICAL_PATH {
                    diagnostics.push(ParityDiagnostic::UncoveredReservedPath {
                        reserved_pattern: raw_pattern.clone(),
                        witness_path: witness,
                    });
                }
            }
            SinglePatternOutcome::Overridden {
                overrides,
                also_uncovered_witness,
            } => {
                for ov in overrides {
                    diagnostics.push(ParityDiagnostic::UncoveredByOverride {
                        reserved_pattern: raw_pattern.clone(),
                        override_line: ov.line,
                        override_pattern: ov.pattern,
                        witness_path: ov.witness,
                    });
                }
                if let Some(witness) = also_uncovered_witness
                    && normalized != CODEOWNERS_CANONICAL_PATH
                {
                    diagnostics.push(ParityDiagnostic::UncoveredReservedPath {
                        reserved_pattern: raw_pattern.clone(),
                        witness_path: Some(witness),
                    });
                }
            }
            SinglePatternOutcome::Indeterminate {
                triggering_patterns,
                reason,
            } => {
                if normalized != CODEOWNERS_CANONICAL_PATH {
                    diagnostics.push(ParityDiagnostic::IndeterminateCoverage {
                        reserved_pattern: raw_pattern.clone(),
                        triggering_patterns,
                        reason,
                    });
                }
            }
        }
    }

    diagnostics.extend(tracked_uncovered_diags);

    CodeownersParityReport {
        diagnostics,
        corroborated_reserved_files,
    }
}

// ============================================================================
// Decidable Pattern AST & Exact Equivalence-Class DFA Verifier
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
enum DecidablePattern {
    ExactFile(Vec<String>),
    RootDirRecursive(Vec<String>),
    RootPathOrDir(Vec<String>),
    RootDirSingleLevel(Vec<String>),
    AnyDepthExact(Vec<String>),
    AnyDepthDir(Vec<String>),
    AnyDepthPathOrDir(Vec<String>),
    AnyDepthBasenameSuffix { suffix: String },
    AnyDepthBasenamePrefix { prefix: String },
    RootDirSingleLevelBasenameSuffix { dir: Vec<String>, suffix: String },
    RootDirRecursiveBasenameSuffix { dir: Vec<String>, suffix: String },
    All,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ParsedPattern {
    Decidable(DecidablePattern),
    Indeterminate,
}

impl DecidablePattern {
    fn root_literal_prefix(&self) -> &[String] {
        match self {
            Self::ExactFile(s)
            | Self::RootDirRecursive(s)
            | Self::RootPathOrDir(s)
            | Self::RootDirSingleLevel(s) => s,
            Self::RootDirSingleLevelBasenameSuffix { dir, .. }
            | Self::RootDirRecursiveBasenameSuffix { dir, .. } => dir,
            Self::AnyDepthExact(_)
            | Self::AnyDepthDir(_)
            | Self::AnyDepthPathOrDir(_)
            | Self::AnyDepthBasenameSuffix { .. }
            | Self::AnyDepthBasenamePrefix { .. }
            | Self::All => &[],
        }
    }

    fn collect_literal_chars(&self, out: &mut BTreeSet<char>) {
        let mut add_str = |s: &str| {
            for ch in s.chars() {
                if ch != '/' {
                    out.insert(ch);
                }
            }
        };
        match self {
            Self::ExactFile(segs)
            | Self::RootDirRecursive(segs)
            | Self::RootPathOrDir(segs)
            | Self::RootDirSingleLevel(segs)
            | Self::AnyDepthExact(segs)
            | Self::AnyDepthDir(segs)
            | Self::AnyDepthPathOrDir(segs) => {
                for seg in segs {
                    add_str(seg);
                }
            }
            Self::AnyDepthBasenameSuffix { suffix } => add_str(suffix),
            Self::AnyDepthBasenamePrefix { prefix } => add_str(prefix),
            Self::RootDirSingleLevelBasenameSuffix { dir, suffix }
            | Self::RootDirRecursiveBasenameSuffix { dir, suffix } => {
                for seg in dir {
                    add_str(seg);
                }
                add_str(suffix);
            }
            Self::All => {}
        }
    }

    fn matches_segments(&self, segs: &[&str]) -> bool {
        if segs.is_empty() {
            return false;
        }
        match self {
            Self::All => true,
            Self::ExactFile(target) => segments_eq(segs, target),
            Self::RootDirRecursive(prefix) => {
                segs.len() > prefix.len() && segments_eq(&segs[..prefix.len()], prefix)
            }
            Self::RootPathOrDir(prefix) => {
                segs.len() >= prefix.len() && segments_eq(&segs[..prefix.len()], prefix)
            }
            Self::RootDirSingleLevel(prefix) => {
                segs.len() == prefix.len() + 1 && segments_eq(&segs[..prefix.len()], prefix)
            }
            Self::AnyDepthExact(suffix) => {
                segs.len() >= suffix.len()
                    && segments_eq(&segs[segs.len() - suffix.len()..], suffix)
            }
            Self::AnyDepthDir(dir) => contains_contiguous_dir(segs, dir),
            Self::AnyDepthPathOrDir(target) => {
                (segs.len() >= target.len()
                    && segments_eq(&segs[segs.len() - target.len()..], target))
                    || contains_contiguous_dir(segs, target)
            }
            Self::AnyDepthBasenameSuffix { suffix } => {
                segs.last().is_some_and(|s| s.ends_with(suffix.as_str()))
            }
            Self::AnyDepthBasenamePrefix { prefix } => {
                segs.last().is_some_and(|s| s.starts_with(prefix.as_str()))
            }
            Self::RootDirSingleLevelBasenameSuffix { dir, suffix } => {
                segs.len() == dir.len() + 1
                    && segments_eq(&segs[..dir.len()], dir)
                    && segs[dir.len()].ends_with(suffix.as_str())
            }
            Self::RootDirRecursiveBasenameSuffix { dir, suffix } => {
                segs.len() > dir.len()
                    && segments_eq(&segs[..dir.len()], dir)
                    && segs.last().is_some_and(|s| s.ends_with(suffix.as_str()))
            }
        }
    }
}

fn segments_eq(a: &[&str], b: &[String]) -> bool {
    a.len() == b.len() && a.iter().zip(b.iter()).all(|(x, y)| *x == y.as_str())
}

fn contains_contiguous_dir(segs: &[&str], target: &[String]) -> bool {
    if target.is_empty() || segs.len() <= target.len() {
        return false;
    }
    let max_start = segs.len() - target.len();
    (0..max_start).any(|i| segments_eq(&segs[i..i + target.len()], target))
}

fn contains_glob_meta(s: &str) -> bool {
    s.contains('*')
        || s.contains('?')
        || s.contains('[')
        || s.contains(']')
        || s.contains('{')
        || s.contains('}')
}

fn parse_literal_segments(s: &str) -> Option<Vec<String>> {
    if s.is_empty() || contains_glob_meta(s) {
        return None;
    }
    let mut segs = Vec::new();
    for seg in s.split('/') {
        if seg.is_empty() {
            return None;
        }
        segs.push(seg.to_string());
    }
    if segs.is_empty() { None } else { Some(segs) }
}

/// Parses a normalized `globset` (`literal_separator(false)`) pattern from
/// `merge.require_human_paths` into the decidable AST.
fn parse_globset_pattern(normalized: &str) -> ParsedPattern {
    if normalized.is_empty()
        || normalized.starts_with('!')
        || normalized.contains('?')
        || normalized.contains('[')
        || normalized.contains(']')
        || normalized.contains('{')
        || normalized.contains('}')
        || normalized.ends_with('/')
        || normalized
            .chars()
            .any(|c| c.is_control() || (c.is_whitespace() && c != ' '))
    {
        return ParsedPattern::Indeterminate;
    }

    if matches!(normalized, "*" | "**" | "**/*") {
        return ParsedPattern::Decidable(DecidablePattern::All);
    }

    // Exact path without wildcards.
    if let Some(segs) = parse_literal_segments(normalized) {
        return ParsedPattern::Decidable(DecidablePattern::ExactFile(segs));
    }

    // `**/dir/**` or `**/dir/**/*`
    if let Some(rest) = normalized.strip_prefix("**/") {
        if let Some(mid) = rest
            .strip_suffix("/**/*")
            .or_else(|| rest.strip_suffix("/**"))
            && let Some(segs) = parse_literal_segments(mid)
        {
            return ParsedPattern::Decidable(DecidablePattern::AnyDepthDir(segs));
        }
        // `**/*.ext`
        if let Some(suffix) = rest.strip_prefix('*')
            && !suffix.is_empty()
            && !suffix.contains('/')
            && !contains_glob_meta(suffix)
        {
            return ParsedPattern::Decidable(DecidablePattern::AnyDepthBasenameSuffix {
                suffix: suffix.to_string(),
            });
        }
        // `**/AGENTS.md` or `**/sub/path`
        if let Some(segs) = parse_literal_segments(rest) {
            return ParsedPattern::Decidable(DecidablePattern::AnyDepthExact(segs));
        }
        return ParsedPattern::Indeterminate;
    }

    // `*.ext` (single `*` at start, no `/`, literal non-empty suffix)
    if let Some(suffix) = normalized.strip_prefix('*')
        && !suffix.is_empty()
        && !suffix.contains('/')
        && !contains_glob_meta(suffix)
    {
        return ParsedPattern::Decidable(DecidablePattern::AnyDepthBasenameSuffix {
            suffix: suffix.to_string(),
        });
    }

    // `dir/**`, `dir/**/*`, or `dir/*` (in globset with literal_separator(false), `*` crosses `/`).
    if let Some(prefix) = normalized
        .strip_suffix("/**/*")
        .or_else(|| normalized.strip_suffix("/**"))
        .or_else(|| normalized.strip_suffix("/*"))
        && let Some(segs) = parse_literal_segments(prefix)
    {
        return ParsedPattern::Decidable(DecidablePattern::RootDirRecursive(segs));
    }

    // `dir/**/*.ext` or `dir/*.ext` (both cross `/` under globset literal_separator(false)).
    if let Some((dir_part, last)) = normalized.rsplit_once('/') {
        let dir_clean = dir_part.strip_suffix("/**").unwrap_or(dir_part);
        if let Some(suffix) = last.strip_prefix('*')
            && !suffix.is_empty()
            && !contains_glob_meta(suffix)
            && let Some(dir_segs) = parse_literal_segments(dir_clean)
        {
            return ParsedPattern::Decidable(DecidablePattern::RootDirRecursiveBasenameSuffix {
                dir: dir_segs,
                suffix: suffix.to_string(),
            });
        }
    }

    ParsedPattern::Indeterminate
}

fn segment_as_literal(seg: &[PatternAtom]) -> Option<String> {
    if seg.is_empty() {
        return None;
    }
    let mut out = String::with_capacity(seg.len());
    for atom in seg {
        match atom {
            PatternAtom::Literal(ch) => out.push(*ch),
            _ => return None,
        }
    }
    Some(out)
}

fn segments_as_literals(segs: &[&[PatternAtom]]) -> Option<Vec<String>> {
    if segs.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(segs.len());
    for seg in segs {
        out.push(segment_as_literal(seg)?);
    }
    Some(out)
}

fn is_single_star_seg(seg: &[PatternAtom]) -> bool {
    seg == [PatternAtom::Star]
}

fn is_double_star_seg(seg: &[PatternAtom]) -> bool {
    seg == [PatternAtom::Star, PatternAtom::Star]
}

fn strip_star_prefix_literal(seg: &[PatternAtom]) -> Option<String> {
    let rest = seg.strip_prefix(&[PatternAtom::Star])?;
    segment_as_literal(rest)
}

fn strip_star_suffix_literal(seg: &[PatternAtom]) -> Option<String> {
    let prefix = seg.strip_suffix(&[PatternAtom::Star])?;
    segment_as_literal(prefix)
}

fn split_atom_segments(atoms: &[PatternAtom]) -> Option<Vec<&[PatternAtom]>> {
    if atoms.is_empty() {
        return None;
    }
    let mut segs = Vec::new();
    let mut start = 0usize;
    for (idx, atom) in atoms.iter().enumerate() {
        if *atom == PatternAtom::Slash {
            if idx == start {
                return None;
            }
            segs.push(&atoms[start..idx]);
            start = idx + 1;
        }
    }
    if start == atoms.len() {
        return None;
    }
    segs.push(&atoms[start..]);
    Some(segs)
}

/// Parses a `CODEOWNERS` rule's raw pattern (preserving backslash escapes) into the decidable
/// AST. Pattern matching is strictly independent of whether the rule declares owners.
fn parse_codeowners_pattern(raw_pattern: &str) -> ParsedPattern {
    let Some(atoms) = parse_codeowners_atoms(raw_pattern) else {
        return ParsedPattern::Indeterminate;
    };
    if atoms.contains(&PatternAtom::Question) {
        return ParsedPattern::Indeterminate;
    }

    if is_catch_all_atoms(&atoms) {
        return ParsedPattern::Decidable(DecidablePattern::All);
    }

    let leading_slash = atoms.first() == Some(&PatternAtom::Slash);
    let trailing_slash = atoms.last() == Some(&PatternAtom::Slash);

    let mut start = 0usize;
    while start < atoms.len() && atoms[start] == PatternAtom::Slash {
        start += 1;
    }
    let mut end = atoms.len();
    while end > start && atoms[end - 1] == PatternAtom::Slash {
        end -= 1;
    }
    let trimmed = &atoms[start..end];
    let Some(segs) = split_atom_segments(trimmed) else {
        return ParsedPattern::Indeterminate;
    };

    // Patterns starting with `**/` are unanchored.
    if segs.len() >= 2 && is_double_star_seg(segs[0]) {
        let rest = &segs[1..];
        if trailing_slash {
            if let Some(lit_segs) = segments_as_literals(rest) {
                return ParsedPattern::Decidable(DecidablePattern::AnyDepthDir(lit_segs));
            }
            return ParsedPattern::Indeterminate;
        }
        if rest.len() >= 3
            && is_double_star_seg(rest[rest.len() - 2])
            && is_single_star_seg(rest[rest.len() - 1])
            && let Some(lit_segs) = segments_as_literals(&rest[..rest.len() - 2])
        {
            return ParsedPattern::Decidable(DecidablePattern::AnyDepthDir(lit_segs));
        }
        if rest.len() >= 2
            && is_double_star_seg(rest[rest.len() - 1])
            && let Some(lit_segs) = segments_as_literals(&rest[..rest.len() - 1])
        {
            return ParsedPattern::Decidable(DecidablePattern::AnyDepthDir(lit_segs));
        }
        if let Some(lit_segs) = segments_as_literals(rest) {
            return ParsedPattern::Decidable(DecidablePattern::AnyDepthPathOrDir(lit_segs));
        }
        if rest.len() == 1 {
            if let Some(suffix) = strip_star_prefix_literal(rest[0]) {
                return ParsedPattern::Decidable(DecidablePattern::AnyDepthBasenameSuffix {
                    suffix,
                });
            }
            if let Some(prefix) = strip_star_suffix_literal(rest[0]) {
                return ParsedPattern::Decidable(DecidablePattern::AnyDepthBasenamePrefix {
                    prefix,
                });
            }
        }
        return ParsedPattern::Indeterminate;
    }

    let has_internal_slash = segs.len() > 1;
    let anchored = leading_slash || has_internal_slash;

    if !anchored {
        // Single-segment unanchored pattern: `name`, `dir/`, `*.ext`, `prefix*`.
        if let Some(lit) = segment_as_literal(segs[0]) {
            return if trailing_slash {
                ParsedPattern::Decidable(DecidablePattern::AnyDepthDir(vec![lit]))
            } else {
                ParsedPattern::Decidable(DecidablePattern::AnyDepthPathOrDir(vec![lit]))
            };
        }
        if !trailing_slash {
            if let Some(suffix) = strip_star_prefix_literal(segs[0]) {
                return ParsedPattern::Decidable(DecidablePattern::AnyDepthBasenameSuffix {
                    suffix,
                });
            }
            if let Some(prefix) = strip_star_suffix_literal(segs[0]) {
                return ParsedPattern::Decidable(DecidablePattern::AnyDepthBasenamePrefix {
                    prefix,
                });
            }
        }
        return ParsedPattern::Indeterminate;
    }

    // Root-anchored patterns.
    if trailing_slash {
        if let Some(lit_segs) = segments_as_literals(&segs) {
            return ParsedPattern::Decidable(DecidablePattern::RootDirRecursive(lit_segs));
        }
        return ParsedPattern::Indeterminate;
    }

    if let Some(lit_segs) = segments_as_literals(&segs) {
        return ParsedPattern::Decidable(DecidablePattern::RootPathOrDir(lit_segs));
    }

    if segs.len() >= 3
        && is_double_star_seg(segs[segs.len() - 2])
        && is_single_star_seg(segs[segs.len() - 1])
        && let Some(lit_segs) = segments_as_literals(&segs[..segs.len() - 2])
    {
        return ParsedPattern::Decidable(DecidablePattern::RootDirRecursive(lit_segs));
    }

    if segs.len() >= 2
        && is_double_star_seg(segs[segs.len() - 1])
        && let Some(lit_segs) = segments_as_literals(&segs[..segs.len() - 1])
    {
        return ParsedPattern::Decidable(DecidablePattern::RootDirRecursive(lit_segs));
    }

    if segs.len() >= 2
        && is_single_star_seg(segs[segs.len() - 1])
        && let Some(lit_segs) = segments_as_literals(&segs[..segs.len() - 1])
    {
        return ParsedPattern::Decidable(DecidablePattern::RootDirSingleLevel(lit_segs));
    }

    // Root-anchored single-level extension glob: `/*.ext`
    if segs.len() == 1 {
        if let Some(suffix) = strip_star_prefix_literal(segs[0]) {
            return ParsedPattern::Decidable(DecidablePattern::RootDirSingleLevelBasenameSuffix {
                dir: Vec::new(),
                suffix,
            });
        }
        return ParsedPattern::Indeterminate;
    }

    // Root-anchored `/dir/*.ext` or `/dir/**/*.ext`
    let dir_segs = &segs[..segs.len() - 1];
    let last = segs[segs.len() - 1];
    if let Some(suffix) = strip_star_prefix_literal(last) {
        if dir_segs.len() >= 2
            && is_double_star_seg(dir_segs[dir_segs.len() - 1])
            && let Some(lit_dir) = segments_as_literals(&dir_segs[..dir_segs.len() - 1])
        {
            return ParsedPattern::Decidable(DecidablePattern::RootDirRecursiveBasenameSuffix {
                dir: lit_dir,
                suffix,
            });
        }
        if let Some(lit_dir) = segments_as_literals(dir_segs) {
            return ParsedPattern::Decidable(DecidablePattern::RootDirSingleLevelBasenameSuffix {
                dir: lit_dir,
                suffix,
            });
        }
    }

    ParsedPattern::Indeterminate
}

/// Extracts provably leading literal root-anchored segments from an indeterminate `CODEOWNERS`
/// raw pattern (so `/other/a/*/b` does not trigger `IndeterminateCoverage` for `.fabrica/**`).
fn extract_raw_root_literal_prefix(raw_pattern: &str) -> Vec<String> {
    struct RawSeg {
        literal: String,
        has_meta: bool,
        raw_stars: usize,
        raw_non_stars: usize,
    }

    impl RawSeg {
        fn new() -> Self {
            Self {
                literal: String::new(),
                has_meta: false,
                raw_stars: 0,
                raw_non_stars: 0,
            }
        }
        fn is_empty(&self) -> bool {
            self.raw_stars == 0 && self.raw_non_stars == 0
        }
        fn is_double_star(&self) -> bool {
            self.raw_stars == 2 && self.raw_non_stars == 0
        }
    }

    if raw_pattern.is_empty() || raw_pattern.starts_with('!') {
        return Vec::new();
    }

    let mut leading_slash = false;
    let mut segs: Vec<RawSeg> = Vec::new();
    let mut current = RawSeg::new();
    let mut chars = raw_pattern.char_indices();

    while let Some((idx, ch)) = chars.next() {
        match ch {
            '\\' => {
                let Some((_, next_ch)) = chars.next() else {
                    return Vec::new();
                };
                if next_ch == '/' {
                    return Vec::new();
                }
                current.literal.push(next_ch);
                current.raw_non_stars += 1;
            }
            '/' => {
                if idx == 0 && current.is_empty() {
                    leading_slash = true;
                } else if !current.is_empty() {
                    segs.push(current);
                    current = RawSeg::new();
                }
            }
            '*' => {
                current.has_meta = true;
                current.raw_stars += 1;
            }
            '?' | '[' | ']' | '{' | '}' => {
                current.has_meta = true;
                current.raw_non_stars += 1;
            }
            _ => {
                current.literal.push(ch);
                current.raw_non_stars += 1;
            }
        }
    }
    if !current.is_empty() {
        segs.push(current);
    }

    if segs.is_empty() || segs[0].is_double_star() {
        return Vec::new();
    }

    let anchored = leading_slash || segs.len() > 1;
    if !anchored {
        return Vec::new();
    }

    let mut prefix = Vec::new();
    for seg in segs {
        if seg.has_meta || seg.literal.is_empty() {
            break;
        }
        prefix.push(seg.literal);
    }
    prefix
}

fn prefixes_provably_disjoint(a: &[String], b: &[String]) -> bool {
    a.iter().zip(b.iter()).any(|(x, y)| x != y)
}

/// Single-path `.gitignore`-subset matcher for `CodeownersFile::evaluate_path`, handling both
/// decidable patterns and valid non-unsupported general globs with escape preservation.
fn codeowners_pattern_matches_path(raw_pattern: &str, normalized_path: &str) -> bool {
    let segs: Vec<&str> = normalized_path
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    if segs.is_empty() {
        return false;
    }

    if let ParsedPattern::Decidable(dec) = parse_codeowners_pattern(raw_pattern) {
        return dec.matches_segments(&segs);
    }

    // Fallback regex compilation for valid general CODEOWNERS globs (e.g., `/a/*/b`).
    codeowners_fallback_regex(raw_pattern).is_some_and(|re| re.is_match(normalized_path))
}

fn codeowners_fallback_regex(raw_pattern: &str) -> Option<Regex> {
    let atoms = parse_codeowners_atoms(raw_pattern)?;

    let leading_slash = atoms.first() == Some(&PatternAtom::Slash);
    let trailing_slash = atoms.last() == Some(&PatternAtom::Slash);

    let mut start = 0usize;
    while start < atoms.len() && atoms[start] == PatternAtom::Slash {
        start += 1;
    }
    let mut end = atoms.len();
    while end > start && atoms[end - 1] == PatternAtom::Slash {
        end -= 1;
    }
    let trimmed = &atoms[start..end];
    if trimmed.is_empty() {
        return None;
    }

    let starts_with_double_star_slash = trimmed.len() >= 3
        && trimmed[0] == PatternAtom::Star
        && trimmed[1] == PatternAtom::Star
        && trimmed[2] == PatternAtom::Slash;
    let has_internal_slash = trimmed.contains(&PatternAtom::Slash);
    let anchored = !starts_with_double_star_slash && (leading_slash || has_internal_slash);

    let mut rx = String::from("^");
    if !anchored {
        rx.push_str("(?:.+/)?");
    }

    let body = if starts_with_double_star_slash {
        &trimmed[3..]
    } else {
        trimmed
    };
    if body.is_empty() {
        return None;
    }

    let mut ended_with_recursive_glob = false;
    let mut i = 0;
    while i < body.len() {
        if i + 2 < body.len()
            && body[i] == PatternAtom::Slash
            && body[i + 1] == PatternAtom::Star
            && body[i + 2] == PatternAtom::Star
            && i + 3 == body.len()
        {
            rx.push_str("/.+");
            ended_with_recursive_glob = true;
            i += 3;
        } else if i + 2 < body.len()
            && body[i] == PatternAtom::Star
            && body[i + 1] == PatternAtom::Star
            && body[i + 2] == PatternAtom::Slash
        {
            rx.push_str("(?:.+/)?");
            i += 3;
        } else if i + 1 < body.len()
            && body[i] == PatternAtom::Star
            && body[i + 1] == PatternAtom::Star
        {
            rx.push_str(".*");
            i += 2;
        } else {
            match body[i] {
                PatternAtom::Slash => rx.push('/'),
                PatternAtom::Star => rx.push_str("[^/]*"),
                PatternAtom::Question => rx.push_str("[^/]"),
                PatternAtom::Literal(ch) => rx.push_str(&regex::escape(&ch.to_string())),
            }
            i += 1;
        }
    }

    if ended_with_recursive_glob {
        rx.push('$');
    } else if trailing_slash {
        rx.push_str("/.+$");
    } else {
        let last_seg_start = body
            .iter()
            .rposition(|a| *a == PatternAtom::Slash)
            .map_or(0, |pos| pos + 1);
        let last_seg_has_wildcard = body[last_seg_start..]
            .iter()
            .any(|a| matches!(a, PatternAtom::Star | PatternAtom::Question));
        if last_seg_has_wildcard {
            rx.push('$');
        } else {
            rx.push_str("(?:/.*)?$");
        }
    }
    Regex::new(&rx).ok()
}

struct ParsedCodeownersRule<'a> {
    rule: &'a CodeownersRule,
    parsed: ParsedPattern,
    owned: bool,
    root_literal_prefix: Vec<String>,
}

impl<'a> ParsedCodeownersRule<'a> {
    fn from_rule(rule: &'a CodeownersRule) -> Self {
        let owned = rule.grants_ownership();
        let parsed = if rule.has_unsupported_syntax {
            ParsedPattern::Indeterminate
        } else {
            parse_codeowners_pattern(&rule.raw_pattern)
        };
        let root_literal_prefix = match &parsed {
            ParsedPattern::Decidable(dec) => dec.root_literal_prefix().to_vec(),
            ParsedPattern::Indeterminate => extract_raw_root_literal_prefix(&rule.raw_pattern),
        };
        Self {
            rule,
            parsed,
            owned,
            root_literal_prefix,
        }
    }

    fn is_provably_disjoint_from(&self, reserved_root_prefix: &[String]) -> bool {
        prefixes_provably_disjoint(reserved_root_prefix, &self.root_literal_prefix)
    }
}

#[derive(Debug, Clone)]
struct OverrideHit {
    line: usize,
    pattern: String,
    witness: Option<String>,
}

#[derive(Debug, Clone)]
enum SinglePatternOutcome {
    Covered,
    Uncovered {
        witness: Option<String>,
    },
    Overridden {
        overrides: Vec<OverrideHit>,
        also_uncovered_witness: Option<String>,
    },
    Indeterminate {
        triggering_patterns: Vec<String>,
        reason: String,
    },
}

fn verify_single_reserved_pattern(
    normalized_reserved: &str,
    rules: &[ParsedCodeownersRule<'_>],
) -> SinglePatternOutcome {
    let ParsedPattern::Decidable(reserved_ast) = parse_globset_pattern(normalized_reserved) else {
        return SinglePatternOutcome::Indeterminate {
            triggering_patterns: vec![normalized_reserved.to_string()],
            reason: "reserved pattern falls outside the decidable structural subset".to_string(),
        };
    };

    let reserved_root_prefix = reserved_ast.root_literal_prefix();

    // Collect potentially intersecting rules, keeping the provably-disjoint exemption.
    let mut relevant: Vec<&ParsedCodeownersRule<'_>> = Vec::new();
    let mut indeterminate_patterns: Vec<String> = Vec::new();
    let mut literal_chars = BTreeSet::new();
    reserved_ast.collect_literal_chars(&mut literal_chars);

    for pr in rules {
        if pr.is_provably_disjoint_from(reserved_root_prefix) {
            continue;
        }
        match &pr.parsed {
            ParsedPattern::Decidable(dec) => {
                dec.collect_literal_chars(&mut literal_chars);
                relevant.push(pr);
            }
            ParsedPattern::Indeterminate => {
                indeterminate_patterns.push(pr.rule.raw_pattern.clone());
            }
        }
    }

    // ADR 0021 Section 1: fail closed whenever ANY potentially intersecting CODEOWNERS rule
    // falls outside the decidable subset, regardless of rule order or whether decidable rules
    // alone would otherwise cover the reserved pattern.
    if !indeterminate_patterns.is_empty() {
        return SinglePatternOutcome::Indeterminate {
            triggering_patterns: indeterminate_patterns,
            reason: "intersecting CODEOWNERS rule falls outside the decidable structural subset"
                .to_string(),
        };
    }

    let alphabet = ClassAlphabet::from_chars(&literal_chars);
    let Ok(valid_path_dfa) = build_valid_path_dfa(&alphabet) else {
        return SinglePatternOutcome::Indeterminate {
            triggering_patterns: vec![normalized_reserved.to_string()],
            reason: "DFA state budget exceeded while constructing valid-path automaton".to_string(),
        };
    };

    let Ok(reserved_raw_dfa) = compile_pattern_dfa(&reserved_ast, &alphabet) else {
        return SinglePatternOutcome::Indeterminate {
            triggering_patterns: vec![normalized_reserved.to_string()],
            reason: "DFA state budget exceeded while compiling reserved pattern".to_string(),
        };
    };
    let Ok(mut currently_uncovered) = reserved_raw_dfa.intersect(&valid_path_dfa, MAX_DFA_STATES)
    else {
        return SinglePatternOutcome::Indeterminate {
            triggering_patterns: vec![normalized_reserved.to_string()],
            reason: "DFA state budget exceeded while normalizing reserved pattern".to_string(),
        };
    };

    // Compile decidable DFAs for relevant rules up front.
    let mut rule_dfas: Vec<Dfa> = Vec::with_capacity(relevant.len());
    for pr in &relevant {
        let ParsedPattern::Decidable(dec) = &pr.parsed else {
            unreachable!("indeterminate rules already returned early");
        };
        match compile_pattern_dfa(dec, &alphabet) {
            Ok(dfa) => rule_dfas.push(dfa),
            Err(DfaBudgetExceeded) => {
                return SinglePatternOutcome::Indeterminate {
                    triggering_patterns: vec![pr.rule.raw_pattern.clone()],
                    reason: "DFA state budget exceeded while compiling CODEOWNERS rule".to_string(),
                };
            }
        }
    }

    let mut overrides = Vec::new();
    let mut unowned_never_covered_witness: Option<String> = None;

    for i in (0..relevant.len()).rev() {
        let pr = relevant[i];
        let dfa = &rule_dfas[i];
        if pr.owned {
            let Ok(next) = currently_uncovered.difference(dfa, MAX_DFA_STATES) else {
                return SinglePatternOutcome::Indeterminate {
                    triggering_patterns: vec![pr.rule.raw_pattern.clone()],
                    reason: "DFA state budget exceeded during coverage proof".to_string(),
                };
            };
            currently_uncovered = next;
            if currently_uncovered.is_empty() {
                break;
            }
        } else {
            let Ok(hit) = currently_uncovered.intersect(dfa, MAX_DFA_STATES) else {
                return SinglePatternOutcome::Indeterminate {
                    triggering_patterns: vec![pr.rule.raw_pattern.clone()],
                    reason: "DFA state budget exceeded during override check".to_string(),
                };
            };
            if hit.is_empty() {
                continue;
            }

            // Check whether any earlier owned rule covered parts of `hit` (making this a
            // true last-match-wins override vs. never-owned paths).
            let mut hit_minus_earlier_owned = hit.clone();
            let mut overridden_witness: Option<String> = None;

            for j in 0..i {
                if !relevant[j].owned {
                    continue;
                }
                let earlier_dfa = &rule_dfas[j];
                if overridden_witness.is_none()
                    && let Ok(overlap) = hit.intersect(earlier_dfa, MAX_DFA_STATES)
                {
                    overridden_witness = overlap.find_witness(&alphabet);
                }
                if let Ok(rem) = hit_minus_earlier_owned.difference(earlier_dfa, MAX_DFA_STATES) {
                    hit_minus_earlier_owned = rem;
                }
            }

            if overridden_witness.is_some() {
                overrides.push(OverrideHit {
                    line: pr.rule.line,
                    pattern: pr.rule.raw_pattern.clone(),
                    witness: overridden_witness,
                });
                if unowned_never_covered_witness.is_none() {
                    unowned_never_covered_witness = hit_minus_earlier_owned.find_witness(&alphabet);
                }
            } else if unowned_never_covered_witness.is_none() {
                unowned_never_covered_witness = hit.find_witness(&alphabet);
            }

            let Ok(next) = currently_uncovered.difference(dfa, MAX_DFA_STATES) else {
                return SinglePatternOutcome::Indeterminate {
                    triggering_patterns: vec![pr.rule.raw_pattern.clone()],
                    reason: "DFA state budget exceeded during override subtraction".to_string(),
                };
            };
            currently_uncovered = next;
            if currently_uncovered.is_empty() {
                break;
            }
        }
    }

    if !overrides.is_empty() {
        overrides.reverse(); // Restore source line order.
        let also_uncovered = currently_uncovered
            .find_witness(&alphabet)
            .or(unowned_never_covered_witness);
        return SinglePatternOutcome::Overridden {
            overrides,
            also_uncovered_witness: also_uncovered,
        };
    }

    if let Some(witness) = currently_uncovered
        .find_witness(&alphabet)
        .or(unowned_never_covered_witness)
    {
        return SinglePatternOutcome::Uncovered {
            witness: Some(witness),
        };
    }

    SinglePatternOutcome::Covered
}

// ============================================================================
// Minimal Equivalence-Class NFA -> DFA Engine
// ============================================================================

#[derive(Debug, Clone, Copy)]
struct DfaBudgetExceeded;

struct ClassAlphabet {
    char_to_class: BTreeMap<char, usize>,
    class_to_rep: Vec<char>,
}

impl ClassAlphabet {
    const SLASH_CLASS: usize = 0;

    fn from_chars(literals: &BTreeSet<char>) -> Self {
        let mut char_to_class = BTreeMap::new();
        let mut class_to_rep = vec!['/'];
        for &ch in literals {
            if ch != '/' {
                let cls = class_to_rep.len();
                char_to_class.insert(ch, cls);
                class_to_rep.push(ch);
            }
        }
        // Pick a readable representative character not present in `literals` for OTHER_NON_SLASH.
        let other_rep = ('a'..='z')
            .chain('0'..='9')
            .chain(['_', '-', '~'])
            .find(|c| !char_to_class.contains_key(c))
            .unwrap_or_else(|| {
                (0x0080u32..0x0400u32)
                    .filter_map(char::from_u32)
                    .find(|c| !char_to_class.contains_key(c))
                    .unwrap_or('x')
            });
        class_to_rep.push(other_rep);
        Self {
            char_to_class,
            class_to_rep,
        }
    }

    fn num_classes(&self) -> usize {
        self.class_to_rep.len()
    }

    fn class_of(&self, ch: char) -> usize {
        if ch == '/' {
            Self::SLASH_CLASS
        } else {
            self.char_to_class
                .get(&ch)
                .copied()
                .unwrap_or(self.class_to_rep.len() - 1)
        }
    }

    fn rep_char(&self, cls: usize) -> char {
        self.class_to_rep[cls]
    }
}

#[derive(Default)]
struct Nfa {
    eps: Vec<Vec<usize>>,
    trans: Vec<Vec<(usize, usize)>>,
    accept: Vec<bool>,
}

impl Nfa {
    fn add_state(&mut self, accept: bool) -> usize {
        let id = self.eps.len();
        self.eps.push(Vec::new());
        self.trans.push(Vec::new());
        self.accept.push(accept);
        id
    }

    fn add_eps(&mut self, from: usize, to: usize) {
        self.eps[from].push(to);
    }

    fn add_class(&mut self, from: usize, cls: usize, to: usize) {
        self.trans[from].push((cls, to));
    }

    fn add_any_non_slash(&mut self, from: usize, num_classes: usize, to: usize) {
        for cls in 1..num_classes {
            self.trans[from].push((cls, to));
        }
    }

    fn append_literal(&mut self, start: usize, text: &str, alphabet: &ClassAlphabet) -> usize {
        let mut cur = start;
        for ch in text.chars() {
            let next = self.add_state(false);
            self.add_class(cur, alphabet.class_of(ch), next);
            cur = next;
        }
        cur
    }

    fn append_segments(
        &mut self,
        start: usize,
        segs: &[String],
        alphabet: &ClassAlphabet,
    ) -> usize {
        let mut cur = start;
        for (i, seg) in segs.iter().enumerate() {
            if i > 0 {
                let after_slash = self.add_state(false);
                self.add_class(cur, ClassAlphabet::SLASH_CLASS, after_slash);
                cur = after_slash;
            }
            cur = self.append_literal(cur, seg, alphabet);
        }
        cur
    }

    /// Appends `(NON_SLASH+ '/')*`.
    fn append_any_dir_prefix(&mut self, start: usize, num_classes: usize) -> usize {
        let out = self.add_state(false);
        let seg_non_empty = self.add_state(false);
        self.add_eps(start, out);
        self.add_any_non_slash(start, num_classes, seg_non_empty);
        self.add_any_non_slash(seg_non_empty, num_classes, seg_non_empty);
        self.add_class(seg_non_empty, ClassAlphabet::SLASH_CLASS, start);
        out
    }

    /// Appends `'/' NON_SLASH+ ('/' NON_SLASH+)*`.
    fn append_nonempty_subpath(&mut self, start: usize, num_classes: usize) -> usize {
        let after_slash = self.add_state(false);
        let in_seg = self.add_state(false);
        self.add_class(start, ClassAlphabet::SLASH_CLASS, after_slash);
        self.add_any_non_slash(after_slash, num_classes, in_seg);
        self.add_any_non_slash(in_seg, num_classes, in_seg);
        self.add_class(in_seg, ClassAlphabet::SLASH_CLASS, after_slash);
        in_seg
    }

    /// Appends `NON_SLASH*`.
    fn append_any_non_slash_star(&mut self, start: usize, num_classes: usize) -> usize {
        let s = self.add_state(false);
        self.add_eps(start, s);
        self.add_any_non_slash(s, num_classes, s);
        s
    }

    /// Appends `NON_SLASH+`.
    fn append_any_non_slash_plus(&mut self, start: usize, num_classes: usize) -> usize {
        let s = self.add_state(false);
        self.add_any_non_slash(start, num_classes, s);
        self.add_any_non_slash(s, num_classes, s);
        s
    }

    fn eps_closure(&self, seeds: &[usize]) -> Vec<usize> {
        let mut visited = vec![false; self.eps.len()];
        let mut stack = Vec::new();
        for &s in seeds {
            if !visited[s] {
                visited[s] = true;
                stack.push(s);
            }
        }
        while let Some(u) = stack.pop() {
            for &v in &self.eps[u] {
                if !visited[v] {
                    visited[v] = true;
                    stack.push(v);
                }
            }
        }
        visited
            .into_iter()
            .enumerate()
            .filter_map(|(i, v)| v.then_some(i))
            .collect()
    }

    fn to_dfa(&self, num_classes: usize, max_states: usize) -> Result<Dfa, DfaBudgetExceeded> {
        let start_set = self.eps_closure(&[0]);
        let mut set_to_id: BTreeMap<Vec<usize>, usize> = BTreeMap::new();
        let mut queue: VecDeque<Vec<usize>> = VecDeque::new();

        set_to_id.insert(start_set.clone(), 0);
        queue.push_back(start_set);

        let mut transitions: Vec<Vec<usize>> = Vec::new();
        let mut accept: Vec<bool> = Vec::new();

        while let Some(state_set) = queue.pop_front() {
            let is_accept = state_set.iter().any(|&s| self.accept[s]);
            accept.push(is_accept);
            let mut row = vec![0usize; num_classes];

            for (cls, cell) in row.iter_mut().enumerate() {
                let mut next_seeds = Vec::new();
                for &u in &state_set {
                    for &(t_cls, v) in &self.trans[u] {
                        if t_cls == cls {
                            next_seeds.push(v);
                        }
                    }
                }
                let next_set = self.eps_closure(&next_seeds);
                let next_id = if let Some(&id) = set_to_id.get(&next_set) {
                    id
                } else {
                    let id = set_to_id.len();
                    if id >= max_states {
                        return Err(DfaBudgetExceeded);
                    }
                    set_to_id.insert(next_set.clone(), id);
                    queue.push_back(next_set);
                    id
                };
                *cell = next_id;
            }
            transitions.push(row);
        }

        Ok(Dfa {
            start: 0,
            num_classes,
            transitions,
            accept,
        }
        .prune_dead())
    }
}

#[derive(Debug, Clone)]
struct Dfa {
    start: usize,
    num_classes: usize,
    transitions: Vec<Vec<usize>>,
    accept: Vec<bool>,
}

impl Dfa {
    fn is_empty(&self) -> bool {
        !self.accept.iter().any(|&a| a)
    }

    fn product<F>(
        &self,
        other: &Self,
        max_states: usize,
        accept_fn: F,
    ) -> Result<Self, DfaBudgetExceeded>
    where
        F: Fn(bool, bool) -> bool,
    {
        debug_assert_eq!(self.num_classes, other.num_classes);
        let num_classes = self.num_classes;

        let mut pair_to_id: BTreeMap<(usize, usize), usize> = BTreeMap::new();
        let mut queue: VecDeque<(usize, usize)> = VecDeque::new();
        pair_to_id.insert((self.start, other.start), 0);
        queue.push_back((self.start, other.start));

        let mut transitions = Vec::new();
        let mut accept = Vec::new();

        while let Some((sa, sb)) = queue.pop_front() {
            accept.push(accept_fn(self.accept[sa], other.accept[sb]));
            let mut row = vec![0usize; num_classes];
            for (cls, cell) in row.iter_mut().enumerate() {
                let pair = (self.transitions[sa][cls], other.transitions[sb][cls]);
                let id = if let Some(&existing) = pair_to_id.get(&pair) {
                    existing
                } else {
                    let next_id = pair_to_id.len();
                    if next_id >= max_states {
                        return Err(DfaBudgetExceeded);
                    }
                    pair_to_id.insert(pair, next_id);
                    queue.push_back(pair);
                    next_id
                };
                *cell = id;
            }
            transitions.push(row);
        }

        Ok(Self {
            start: 0,
            num_classes,
            transitions,
            accept,
        }
        .prune_dead())
    }

    fn intersect(&self, other: &Self, max_states: usize) -> Result<Self, DfaBudgetExceeded> {
        self.product(other, max_states, |a, b| a && b)
    }

    fn difference(&self, other: &Self, max_states: usize) -> Result<Self, DfaBudgetExceeded> {
        self.product(other, max_states, |a, b| a && !b)
    }

    /// Collapses all non-live states (states that cannot reach any accepting state) into a
    /// single sink state so repeated `difference` operations stay tiny.
    fn prune_dead(self) -> Self {
        let n = self.transitions.len();
        let mut rev: Vec<Vec<usize>> = vec![Vec::new(); n];
        for (u, row) in self.transitions.iter().enumerate() {
            for &v in row {
                rev[v].push(u);
            }
        }
        let mut live = vec![false; n];
        let mut queue = VecDeque::new();
        for (u, &is_acc) in self.accept.iter().enumerate() {
            if is_acc {
                live[u] = true;
                queue.push_back(u);
            }
        }
        while let Some(v) = queue.pop_front() {
            for &u in &rev[v] {
                if !live[u] {
                    live[u] = true;
                    queue.push_back(u);
                }
            }
        }

        if !live[self.start] {
            return Self {
                start: 0,
                num_classes: self.num_classes,
                transitions: vec![vec![0; self.num_classes]],
                accept: vec![false],
            };
        }

        let mut remap = vec![None; n];
        let mut live_states = Vec::new();
        // Keep start at index 0.
        remap[self.start] = Some(0);
        live_states.push(self.start);
        for (u, &is_live) in live.iter().enumerate() {
            if is_live && u != self.start {
                remap[u] = Some(live_states.len());
                live_states.push(u);
            }
        }

        let sink_id = live_states.len();
        let mut needs_sink = false;
        let mut new_trans = Vec::with_capacity(live_states.len() + 1);
        let mut new_accept = Vec::with_capacity(live_states.len() + 1);

        for &u in &live_states {
            new_accept.push(self.accept[u]);
            let mut row = Vec::with_capacity(self.num_classes);
            for &v in &self.transitions[u] {
                if let Some(mapped) = remap[v] {
                    row.push(mapped);
                } else {
                    needs_sink = true;
                    row.push(sink_id);
                }
            }
            new_trans.push(row);
        }

        if needs_sink {
            new_accept.push(false);
            new_trans.push(vec![sink_id; self.num_classes]);
        }

        Self {
            start: 0,
            num_classes: self.num_classes,
            transitions: new_trans,
            accept: new_accept,
        }
    }

    fn find_witness(&self, alphabet: &ClassAlphabet) -> Option<String> {
        let n = self.transitions.len();
        let mut visited = vec![false; n];
        let mut parent: Vec<Option<(usize, usize)>> = vec![None; n];
        let mut queue = VecDeque::new();
        visited[self.start] = true;
        queue.push_back(self.start);

        while let Some(u) = queue.pop_front() {
            if self.accept[u] {
                let mut classes = Vec::new();
                let mut cur = u;
                while let Some((prev, cls)) = parent[cur] {
                    classes.push(cls);
                    cur = prev;
                }
                classes.reverse();
                let path: String = classes.into_iter().map(|c| alphabet.rep_char(c)).collect();
                return Some(path);
            }
            for (cls, &v) in self.transitions[u].iter().enumerate() {
                if !visited[v] {
                    visited[v] = true;
                    parent[v] = Some((u, cls));
                    queue.push_back(v);
                }
            }
        }
        None
    }
}

fn build_valid_path_dfa(alphabet: &ClassAlphabet) -> Result<Dfa, DfaBudgetExceeded> {
    let mut nfa = Nfa::default();
    let start = nfa.add_state(false);
    let in_seg = nfa.append_any_non_slash_plus(start, alphabet.num_classes());
    let after_slash = nfa.add_state(false);
    nfa.add_class(in_seg, ClassAlphabet::SLASH_CLASS, after_slash);
    nfa.add_any_non_slash(after_slash, alphabet.num_classes(), in_seg);
    nfa.accept[in_seg] = true;
    nfa.to_dfa(alphabet.num_classes(), MAX_DFA_STATES)
}

fn compile_pattern_dfa(
    pattern: &DecidablePattern,
    alphabet: &ClassAlphabet,
) -> Result<Dfa, DfaBudgetExceeded> {
    let num_classes = alphabet.num_classes();
    let mut nfa = Nfa::default();
    let start = nfa.add_state(false);

    match pattern {
        DecidablePattern::All => return build_valid_path_dfa(alphabet),
        DecidablePattern::ExactFile(segs) => {
            let end = nfa.append_segments(start, segs, alphabet);
            nfa.accept[end] = true;
        }
        DecidablePattern::RootDirRecursive(prefix) => {
            let after_prefix = nfa.append_segments(start, prefix, alphabet);
            let end = nfa.append_nonempty_subpath(after_prefix, num_classes);
            nfa.accept[end] = true;
        }
        DecidablePattern::RootPathOrDir(segs) => {
            let after_segs = nfa.append_segments(start, segs, alphabet);
            nfa.accept[after_segs] = true;
            let end = nfa.append_nonempty_subpath(after_segs, num_classes);
            nfa.accept[end] = true;
        }
        DecidablePattern::RootDirSingleLevel(prefix) => {
            let after_prefix = nfa.append_segments(start, prefix, alphabet);
            let after_slash = nfa.add_state(false);
            nfa.add_class(after_prefix, ClassAlphabet::SLASH_CLASS, after_slash);
            let end = nfa.append_any_non_slash_plus(after_slash, num_classes);
            nfa.accept[end] = true;
        }
        DecidablePattern::AnyDepthExact(suffix) => {
            let mid = nfa.append_any_dir_prefix(start, num_classes);
            let end = nfa.append_segments(mid, suffix, alphabet);
            nfa.accept[end] = true;
        }
        DecidablePattern::AnyDepthDir(segs) => {
            let mid = nfa.append_any_dir_prefix(start, num_classes);
            let after_segs = nfa.append_segments(mid, segs, alphabet);
            let end = nfa.append_nonempty_subpath(after_segs, num_classes);
            nfa.accept[end] = true;
        }
        DecidablePattern::AnyDepthPathOrDir(segs) => {
            let mid = nfa.append_any_dir_prefix(start, num_classes);
            let after_segs = nfa.append_segments(mid, segs, alphabet);
            nfa.accept[after_segs] = true;
            let end = nfa.append_nonempty_subpath(after_segs, num_classes);
            nfa.accept[end] = true;
        }
        DecidablePattern::AnyDepthBasenameSuffix { suffix } => {
            let mid = nfa.append_any_dir_prefix(start, num_classes);
            let after_star = nfa.append_any_non_slash_star(mid, num_classes);
            let end = nfa.append_literal(after_star, suffix, alphabet);
            nfa.accept[end] = true;
        }
        DecidablePattern::AnyDepthBasenamePrefix { prefix } => {
            let mid = nfa.append_any_dir_prefix(start, num_classes);
            let after_lit = nfa.append_literal(mid, prefix, alphabet);
            let end = nfa.append_any_non_slash_star(after_lit, num_classes);
            nfa.accept[end] = true;
        }
        DecidablePattern::RootDirSingleLevelBasenameSuffix { dir, suffix } => {
            let base = if dir.is_empty() {
                start
            } else {
                let after_dir = nfa.append_segments(start, dir, alphabet);
                let after_slash = nfa.add_state(false);
                nfa.add_class(after_dir, ClassAlphabet::SLASH_CLASS, after_slash);
                after_slash
            };
            let after_star = nfa.append_any_non_slash_star(base, num_classes);
            let end = nfa.append_literal(after_star, suffix, alphabet);
            nfa.accept[end] = true;
        }
        DecidablePattern::RootDirRecursiveBasenameSuffix { dir, suffix } => {
            let after_dir = nfa.append_segments(start, dir, alphabet);
            let after_slash = nfa.add_state(false);
            nfa.add_class(after_dir, ClassAlphabet::SLASH_CLASS, after_slash);
            let mid = nfa.append_any_dir_prefix(after_slash, num_classes);
            let after_star = nfa.append_any_non_slash_star(mid, num_classes);
            let end = nfa.append_literal(after_star, suffix, alphabet);
            nfa.accept[end] = true;
        }
    }

    nfa.to_dfa(num_classes, MAX_DFA_STATES)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    // ------------------------------------------------------------------------
    // Parser & syntax anomaly tests
    // ------------------------------------------------------------------------

    #[test]
    fn parse_handles_comments_inline_comments_escaped_spaces_and_empty_owner_resets() {
        let content = "\
# Leading comment
   # Indented comment

/.fabrica/ @alice @org/maintainers # inline comment
/path\\ with\\ spaces/ @bob
/dir/file\\#1 @carol # escaped hash in pattern
/.fabrica/public/ # explicit ownerless reset
/.fabrica/reset-no-comment/
";
        let file = CodeownersFile::parse(content);
        assert!(file.anomalies.is_empty(), "anomalies: {:?}", file.anomalies);
        assert_eq!(file.rules.len(), 5);

        assert_eq!(file.rules[0].line, 4);
        assert_eq!(file.rules[0].pattern, "/.fabrica/");
        assert_eq!(file.rules[0].owners, vec!["@alice", "@org/maintainers"]);
        assert!(!file.rules[0].is_unowning_reset);

        assert_eq!(file.rules[1].line, 5);
        assert_eq!(file.rules[1].raw_pattern, r"/path\ with\ spaces/");
        assert_eq!(file.rules[1].pattern, "/path with spaces/");
        assert_eq!(file.rules[1].owners, vec!["@bob"]);

        assert_eq!(file.rules[2].line, 6);
        assert_eq!(file.rules[2].pattern, "/dir/file#1");
        assert_eq!(file.rules[2].owners, vec!["@carol"]);

        assert_eq!(file.rules[3].line, 7);
        assert_eq!(file.rules[3].pattern, "/.fabrica/public/");
        assert_eq!(file.rules[3].owners, Vec::<String>::new());
        assert!(file.rules[3].is_unowning_reset);

        assert_eq!(file.rules[4].line, 8);
        assert_eq!(file.rules[4].pattern, "/.fabrica/reset-no-comment/");
        assert!(file.rules[4].is_unowning_reset);
    }

    #[test]
    fn parse_flags_bot_owners_malformed_tokens_unsupported_syntax_and_catch_alls() {
        let content = "\
/.fabrica/ @octo-agent-carlos[bot] not-a-handle @org/a/b @alice
!/.fabrica/public/ @alice
/tools/[a-z] @alice
/deploy/{a,b} @alice
* @alice
/* @alice
/** @alice
** @alice
**/* @alice
*
";
        let file = CodeownersFile::parse(content);

        // Bot owner
        assert!(file.anomalies.iter().any(|a| matches!(
            a,
            CodeownersSyntaxAnomaly::BotOwner { line: 1, owner } if owner == "@octo-agent-carlos[bot]"
        )));
        // Malformed owners
        assert!(file.anomalies.iter().any(|a| matches!(
            a,
            CodeownersSyntaxAnomaly::MalformedOwner { line: 1, owner } if owner == "not-a-handle"
        )));
        assert!(file.anomalies.iter().any(|a| matches!(
            a,
            CodeownersSyntaxAnomaly::MalformedOwner { line: 1, owner } if owner == "@org/a/b"
        )));
        // Unsupported pattern syntax: !, [...], {...}
        for bad_line in [2usize, 3, 4] {
            assert!(
                file.anomalies.iter().any(|a| matches!(
                    a,
                    CodeownersSyntaxAnomaly::UnsupportedPatternSyntax { line, .. } if *line == bad_line
                )),
                "expected UnsupportedPatternSyntax on line {bad_line}"
            );
        }
        // Catch-all owned rules (lines 5..=9) emit Warning, while ownerless `*` on line 10 does NOT.
        let catch_all_lines: Vec<usize> = file
            .anomalies
            .iter()
            .filter_map(|a| match a {
                CodeownersSyntaxAnomaly::CatchAllRule { line, .. } => {
                    assert_eq!(a.severity(), GovernanceSeverity::Warning);
                    Some(*line)
                }
                _ => None,
            })
            .collect();
        assert_eq!(catch_all_lines, vec![5, 6, 7, 8, 9]);
    }

    // ------------------------------------------------------------------------
    // globset -> CODEOWNERS translation tests
    // ------------------------------------------------------------------------

    #[test]
    fn translate_glob_to_codeowners_matches_adr_0021_table_and_rejects_unsupported() {
        let valid_cases = [
            (".fabrica/**", "/.fabrica/"),
            (".github/workflows/**", "/.github/workflows/"),
            (".github/CODEOWNERS", "/.github/CODEOWNERS"),
            ("tools/check", "/tools/check"),
            ("**/AGENTS.md", "**/AGENTS.md"),
            (
                "crates/fabrica-core/prompts/**",
                "/crates/fabrica-core/prompts/",
            ),
            ("*.instructions.md", "*.instructions.md"),
            ("README.md", "/README.md"),
            ("./.fabrica/**", "/.fabrica/"),
            ("my dir/**", r"/my\ dir/"),
        ];
        for (input, expected) in valid_cases {
            assert_eq!(
                translate_glob_to_codeowners(input).unwrap(),
                expected,
                "failed for {input}"
            );
        }

        assert!(matches!(
            translate_glob_to_codeowners("{a,b}/**"),
            Err(PatternTranslationError::BraceExpansionUnsupported { .. })
        ));
        assert!(matches!(
            translate_glob_to_codeowners("tools/[a-z]"),
            Err(PatternTranslationError::CharacterClassUnsupported { .. })
        ));
        assert!(matches!(
            translate_glob_to_codeowners("!.fabrica/public/**"),
            Err(PatternTranslationError::NegationUnsupported { .. })
        ));
        assert!(matches!(
            translate_glob_to_codeowners("tools/check?"),
            Err(PatternTranslationError::QuestionMarkUnsupported { .. })
        ));
        assert!(matches!(
            translate_glob_to_codeowners("*"),
            Err(PatternTranslationError::CatchAllUnsupported { .. })
        ));
        assert!(matches!(
            translate_glob_to_codeowners("crates/*/prompts/**"),
            Err(PatternTranslationError::UnsupportedGlobForm { .. })
        ));
    }

    // ------------------------------------------------------------------------
    // Structural coverage & last-match-wins override tests
    // ------------------------------------------------------------------------

    #[test]
    fn verify_parity_passes_for_canonical_fabrica_reserved_paths() {
        let reserved = strings(&[
            ".fabrica/**",
            ".github/CODEOWNERS",
            ".github/workflows/**",
            ".github/instructions/**",
            "**/AGENTS.md",
            "tools/check",
            "tools/tests/**",
            "crates/fabrica-core/prompts/**",
            "deploy/**",
        ]);
        let rendered =
            render_managed_codeowners_block(&reserved, &strings(&["@maintainer"])).unwrap();
        let parsed = CodeownersFile::parse(&rendered);
        let tracked = strings(&[
            ".fabrica/config.yml",
            ".github/CODEOWNERS",
            ".github/workflows/ci.yml",
            ".github/instructions/rust.instructions.md",
            "AGENTS.md",
            "crates/AGENTS.md",
            "tools/check",
            "tools/tests/check-adr.sh",
            "crates/fabrica-core/prompts/review.md",
            "deploy/Dockerfile",
            "crates/fabrica-core/src/lib.rs",
        ]);
        let report = verify_codeowners_parity(&parsed, &reserved, Some(&tracked), &[]);
        assert!(
            report.is_structurally_covered(),
            "unexpected diagnostics: {:?}",
            report.diagnostics
        );
        assert!(!report.has_warnings());
        assert_eq!(report.corroborated_reserved_files, 10);
    }

    #[test]
    fn verify_parity_detects_later_ownerless_override_even_on_empty_directory() {
        let content = "\
/.fabrica/ @maintainer
/.github/CODEOWNERS @maintainer
/.fabrica/public/
";
        let file = CodeownersFile::parse(content);
        let reserved = strings(&[".fabrica/**", ".github/CODEOWNERS"]);
        // Tracked files have NOTHING under .fabrica/public/ — structural verifier must still catch it!
        let tracked = strings(&[".fabrica/config.yml", ".github/CODEOWNERS"]);

        let report = verify_codeowners_parity(&file, &reserved, Some(&tracked), &[]);
        assert!(!report.is_structurally_covered());
        let override_diag = report.diagnostics.iter().find(|d| {
            matches!(
                d,
                ParityDiagnostic::UncoveredByOverride {
                    reserved_pattern,
                    override_line: 3,
                    override_pattern,
                    ..
                } if reserved_pattern == ".fabrica/**" && override_pattern == "/.fabrica/public/"
            )
        });
        assert!(
            override_diag.is_some(),
            "expected UncoveredByOverride, got: {:?}",
            report.diagnostics
        );
        if let Some(ParityDiagnostic::UncoveredByOverride { witness_path, .. }) = override_diag {
            let witness = witness_path.as_deref().expect("witness path");
            assert!(
                witness.starts_with(".fabrica/public/"),
                "unexpected witness: {witness}"
            );
        }
    }

    #[test]
    fn verify_parity_allows_re_covered_override_and_rejects_partial_re_coverage() {
        let reserved = strings(&[".fabrica/**", ".github/CODEOWNERS"]);

        // Fully re-covered by later owned rule: PASS.
        let recovered = CodeownersFile::parse(
            "\
/.fabrica/ @maintainer
/.github/CODEOWNERS @maintainer
/.fabrica/public/
/.fabrica/public/ @security
",
        );
        let ok_report = verify_codeowners_parity(&recovered, &reserved, None, &[]);
        assert!(
            ok_report.is_structurally_covered(),
            "expected pass: {:?}",
            ok_report.diagnostics
        );

        // Only partially re-covered (`/.fabrica/public/sub/` leaves `/.fabrica/public/file` unowned): FAIL.
        let partial = CodeownersFile::parse(
            "\
/.fabrica/ @maintainer
/.github/CODEOWNERS @maintainer
/.fabrica/public/
/.fabrica/public/sub/ @security
",
        );
        let fail_report = verify_codeowners_parity(&partial, &reserved, None, &[]);
        assert!(!fail_report.is_structurally_covered());
        assert!(fail_report.diagnostics.iter().any(|d| matches!(
            d,
            ParityDiagnostic::UncoveredByOverride {
                override_line: 3,
                ..
            }
        )));
    }

    #[test]
    fn verify_parity_rejects_single_level_star_for_recursive_reserved_directory() {
        let file = CodeownersFile::parse(
            "\
/.fabrica/* @maintainer
/.github/CODEOWNERS @maintainer
",
        );
        let reserved = strings(&[".fabrica/**", ".github/CODEOWNERS"]);
        let report = verify_codeowners_parity(&file, &reserved, None, &[]);
        assert!(!report.is_structurally_covered());
        assert!(report.diagnostics.iter().any(|d| matches!(
            d,
            ParityDiagnostic::UncoveredReservedPath { reserved_pattern, .. }
                if reserved_pattern == ".fabrica/**"
        )));
    }

    #[test]
    fn verify_parity_fails_closed_with_indeterminate_coverage_on_unprovable_patterns() {
        let reserved = strings(&[".fabrica/**", ".github/CODEOWNERS"]);

        // Case 1: Reserved pattern outside decidable subset.
        let good_file = CodeownersFile::parse(
            "\
/.fabrica/ @maintainer
/.github/CODEOWNERS @maintainer
",
        );
        let report1 = verify_codeowners_parity(
            &good_file,
            &strings(&[".fabrica/**", ".github/CODEOWNERS", "crates/*/prompts/**"]),
            None,
            &[],
        );
        assert!(!report1.is_structurally_covered());
        assert!(report1.diagnostics.iter().any(|d| matches!(
            d,
            ParityDiagnostic::IndeterminateCoverage { reserved_pattern, .. }
                if reserved_pattern == "crates/*/prompts/**"
        )));

        // Case 2: Intersecting indeterminate unowned reset rule.
        let indeterminate_reset = CodeownersFile::parse(
            "\
/.fabrica/ @maintainer
/.github/CODEOWNERS @maintainer
/.fabrica/*/public
",
        );
        let report2 = verify_codeowners_parity(&indeterminate_reset, &reserved, None, &[]);
        assert!(!report2.is_structurally_covered());
        assert!(report2.diagnostics.iter().any(|d| matches!(
            d,
            ParityDiagnostic::IndeterminateCoverage { reserved_pattern, triggering_patterns, .. }
                if reserved_pattern == ".fabrica/**"
                    && triggering_patterns.iter().any(|p| p == "/.fabrica/*/public")
        )));

        // Case 3: Intersecting indeterminate owned rule that is required to cover reserved pattern.
        let indeterminate_owned = CodeownersFile::parse(
            "\
/.fabrica/*/config.yml @maintainer
/.github/CODEOWNERS @maintainer
",
        );
        let report3 = verify_codeowners_parity(&indeterminate_owned, &reserved, None, &[]);
        assert!(!report3.is_structurally_covered());
        assert!(report3.diagnostics.iter().any(|d| matches!(
            d,
            ParityDiagnostic::IndeterminateCoverage { reserved_pattern, .. }
                if reserved_pattern == ".fabrica/**"
        )));

        // Case 4: Disjoint indeterminate custom rule under /docs/ does NOT block /.fabrica/.
        let disjoint_custom = CodeownersFile::parse(
            "\
/.fabrica/ @maintainer
/.github/CODEOWNERS @maintainer
/docs/*/secret @docs-owner
",
        );
        let report4 = verify_codeowners_parity(&disjoint_custom, &reserved, None, &[]);
        assert!(
            report4.is_structurally_covered(),
            "disjoint custom rule should not fail parity: {:?}",
            report4.diagnostics
        );
    }

    #[test]
    fn verify_parity_enforces_self_protection_shadowed_files_and_catch_all_warning() {
        // Missing self-protection in both CODEOWNERS and config, plus shadowed files.
        let file = CodeownersFile::parse("/.fabrica/ @maintainer\n");
        let tracked = strings(&[
            ".fabrica/config.yml",
            ".github/CODEOWNERS",
            "CODEOWNERS",
            "docs/CODEOWNERS",
        ]);
        let report =
            verify_codeowners_parity(&file, &strings(&[".fabrica/**"]), Some(&tracked), &[]);
        assert!(!report.is_structurally_covered());
        assert!(
            report
                .diagnostics
                .iter()
                .any(|d| matches!(d, ParityDiagnostic::MissingSelfProtection { .. }))
        );
        assert!(
            report
                .diagnostics
                .iter()
                .any(|d| matches!(d, ParityDiagnostic::MissingConfigSelfProtection))
        );
        assert!(report.diagnostics.iter().any(|d| matches!(
            d,
            ParityDiagnostic::ShadowedCodeownersFile { path } if path == "CODEOWNERS"
        )));
        assert!(report.diagnostics.iter().any(|d| matches!(
            d,
            ParityDiagnostic::ShadowedCodeownersFile { path } if path == "docs/CODEOWNERS"
        )));
        assert!(report.diagnostics.iter().any(|d| matches!(
            d,
            ParityDiagnostic::UncoveredTrackedFile { path, .. } if path == ".github/CODEOWNERS"
        )));

        // Catch-all `* @maintainer` covers reserved paths structurally (0 errors) but emits Warning.
        let catch_all = CodeownersFile::parse("* @maintainer\n");
        let catch_all_report = verify_codeowners_parity(
            &catch_all,
            &strings(&[".fabrica/**", ".github/CODEOWNERS"]),
            None,
            &[],
        );
        assert!(catch_all_report.is_structurally_covered());
        assert!(catch_all_report.has_warnings());
        assert!(catch_all_report.warnings().any(|d| matches!(
            d,
            ParityDiagnostic::SyntaxAnomaly {
                anomaly: CodeownersSyntaxAnomaly::CatchAllRule { line: 1, .. }
            }
        )));
    }

    #[test]
    fn corroborate_tracked_files_surfaces_concrete_uncovered_and_overridden_paths() {
        let file = CodeownersFile::parse(
            "\
/.fabrica/ @maintainer
/.github/CODEOWNERS @maintainer
/.fabrica/local.yml
",
        );
        let tracked = strings(&[
            ".fabrica/config.yml",
            ".fabrica/local.yml",
            ".github/CODEOWNERS",
            "tools/check",
            "src/main.rs",
        ]);
        let corr = corroborate_tracked_files(
            &file,
            &strings(&[".fabrica/**", ".github/CODEOWNERS", "tools/check"]),
            &tracked,
        );
        assert_eq!(
            corr.matched_reserved_files,
            vec![
                ".fabrica/config.yml",
                ".fabrica/local.yml",
                ".github/CODEOWNERS",
                "tools/check",
            ]
        );
        assert_eq!(corr.uncovered_files.len(), 2);
        assert_eq!(corr.uncovered_files[0].path, ".fabrica/local.yml");
        assert_eq!(corr.uncovered_files[0].override_line, Some(3));
        assert_eq!(
            corr.uncovered_files[0].override_pattern.as_deref(),
            Some("/.fabrica/local.yml")
        );
        assert_eq!(corr.uncovered_files[1].path, "tools/check");
        assert_eq!(corr.uncovered_files[1].override_line, None);
    }

    // ------------------------------------------------------------------------
    // Managed-block render & byte-preserving sync tests
    // ------------------------------------------------------------------------

    #[test]
    fn managed_block_sync_preserves_surrounding_bytes_and_rejects_missing_or_bad_markers() {
        let reserved = strings(&[".fabrica/**", ".github/workflows/**"]);
        let owners = strings(&["@alice", "@org/maintainers", "@ALICE"]);

        // Never invents placeholder owners.
        assert!(matches!(
            render_managed_codeowners_block(&reserved, &[]),
            Err(CodeownersBlockError::EmptyOwners)
        ));
        assert!(matches!(
            render_managed_codeowners_block(&reserved, &strings(&["@bot-user[bot]"])),
            Err(CodeownersBlockError::InvalidOwner(
                OwnerValidationError::BotOwner { .. }
            ))
        ));

        // Byte-preserving sync with custom rules before and after (including CRLF & no final newline).
        let existing_crlf = "# Custom header comment\r\n/security/ @org/security\r\n\r\n# fabrica:codeowners:start\r\n/.fabrica/ @old-owner\r\n# fabrica:codeowners:end\r\n\r\n# Trailing custom rule (no final newline)\r\n/billing/ @org/finance";
        let synced = sync_managed_codeowners_block(existing_crlf, &reserved, &owners).unwrap();
        let expected_crlf = "\
# Custom header comment\r\n\
/security/ @org/security\r\n\
\r\n\
# fabrica:codeowners:start\r\n\
# Managed by `fabrica init` — mirrors merge.require_human_paths in .fabrica/config.yml.\r\n\
# Do NOT add a catch-all `*` rule here; global ownership blocks autonomous [bot] peer review.\r\n\
/.fabrica/ @alice @org/maintainers\r\n\
/.github/CODEOWNERS @alice @org/maintainers\r\n\
/.github/workflows/ @alice @org/maintainers\r\n\
# fabrica:codeowners:end\r\n\
\r\n\
# Trailing custom rule (no final newline)\r\n\
/billing/ @org/finance";
        assert_eq!(synced, expected_crlf);

        // Missing markers fail cleanly without clobbering.
        assert!(matches!(
            sync_managed_codeowners_block("/security/ @org/security\n", &reserved, &owners),
            Err(CodeownersBlockError::MissingMarkers)
        ));
        // Reversed markers fail cleanly.
        assert!(matches!(
            sync_managed_codeowners_block(
                "# fabrica:codeowners:end\n# fabrica:codeowners:start\n",
                &reserved,
                &owners
            ),
            Err(CodeownersBlockError::InvalidMarkerOrder)
        ));
        // Duplicate markers fail cleanly.
        assert!(matches!(
            sync_managed_codeowners_block(
                "# fabrica:codeowners:start\n# fabrica:codeowners:start\n# fabrica:codeowners:end\n",
                &reserved,
                &owners
            ),
            Err(CodeownersBlockError::DuplicateMarkers)
        ));
    }

    #[test]
    fn verify_parity_handles_basename_extensions_and_unanchored_agents_rules() {
        let file = CodeownersFile::parse(
            "\
/.github/CODEOWNERS @maintainer
AGENTS.md @maintainer
*.md @maintainer
",
        );
        let reserved = strings(&[".github/CODEOWNERS", "**/AGENTS.md", "*.instructions.md"]);
        let report = verify_codeowners_parity(&file, &reserved, None, &[]);
        assert!(
            report.is_structurally_covered(),
            "expected covered: {:?}",
            report.diagnostics
        );

        // Root-anchored `/*.md` does NOT cover nested `*.md`.
        let root_only_md = CodeownersFile::parse(
            "\
/.github/CODEOWNERS @maintainer
/*.md @maintainer
",
        );
        let report2 = verify_codeowners_parity(
            &root_only_md,
            &strings(&[".github/CODEOWNERS", "*.md"]),
            None,
            &[],
        );
        assert!(!report2.is_structurally_covered());
        assert!(report2.diagnostics.iter().any(|d| matches!(
            d,
            ParityDiagnostic::UncoveredReservedPath { reserved_pattern, .. }
                if reserved_pattern == "*.md"
        )));

        // Unanchored `**/AGENTS.md` un-owned under `/docs/` must fail with UncoveredByOverride.
        let overridden_agents = CodeownersFile::parse(
            "\
/.github/CODEOWNERS @maintainer
**/AGENTS.md @maintainer
/docs/
",
        );
        let report3 = verify_codeowners_parity(
            &overridden_agents,
            &strings(&[".github/CODEOWNERS", "**/AGENTS.md"]),
            None,
            &[],
        );
        assert!(!report3.is_structurally_covered());
        assert!(report3.diagnostics.iter().any(|d| matches!(
            d,
            ParityDiagnostic::UncoveredByOverride {
                reserved_pattern,
                override_line: 3,
                ..
            } if reserved_pattern == "**/AGENTS.md"
        )));
    }

    #[test]
    fn verify_parity_handles_escaped_spaces_round_trip_and_global_unowning_reset() {
        let reserved = strings(&[".github/CODEOWNERS", "policy dir/**"]);
        let rendered =
            render_managed_codeowners_block(&reserved, &strings(&["@org/maintainers"])).unwrap();
        assert!(rendered.contains(r"/policy\ dir/ @org/maintainers"));

        let parsed = CodeownersFile::parse(&rendered);
        let tracked = strings(&[".github/CODEOWNERS", "policy dir/rules.yml"]);
        let report = verify_codeowners_parity(&parsed, &reserved, Some(&tracked), &[]);
        assert!(
            report.is_structurally_covered(),
            "escaped-space round-trip should pass: {:?}",
            report.diagnostics
        );

        // Ownerless `*` after owned rules un-owns everything (including self-protection) without
        // emitting a CatchAllRule warning.
        let reset_all = CodeownersFile::parse(
            "\
/.fabrica/ @maintainer
/.github/CODEOWNERS @maintainer
*
",
        );
        let reset_report = verify_codeowners_parity(
            &reset_all,
            &strings(&[".fabrica/**", ".github/CODEOWNERS"]),
            None,
            &[],
        );
        assert!(!reset_report.is_structurally_covered());
        assert!(!reset_report.has_warnings());
        assert!(
            reset_report
                .diagnostics
                .iter()
                .any(|d| matches!(d, ParityDiagnostic::MissingSelfProtection { .. }))
        );
        assert!(reset_report.diagnostics.iter().any(|d| matches!(
            d,
            ParityDiagnostic::UncoveredByOverride {
                reserved_pattern,
                override_line: 3,
                override_pattern,
                ..
            } if reserved_pattern == ".fabrica/**" && override_pattern == "*"
        )));

        // Ownerless extension reset `*.tmp` overrides `/.fabrica/` even when empty.
        let ext_reset = CodeownersFile::parse(
            "\
/.fabrica/ @maintainer
/.github/CODEOWNERS @maintainer
*.tmp
",
        );
        let ext_report = verify_codeowners_parity(
            &ext_reset,
            &strings(&[".fabrica/**", ".github/CODEOWNERS"]),
            None,
            &[],
        );
        assert!(!ext_report.is_structurally_covered());
        assert!(ext_report.diagnostics.iter().any(|d| matches!(
            d,
            ParityDiagnostic::UncoveredByOverride {
                reserved_pattern,
                override_line: 3,
                override_pattern,
                ..
            } if reserved_pattern == ".fabrica/**" && override_pattern == "*.tmp"
        )));
    }

    #[test]
    fn evaluate_path_supports_last_match_wins_and_fallback_globs() {
        let file = CodeownersFile::parse(
            "\
/.fabrica/ @alice
/crates/*/prompts/ @bob
/.fabrica/local/
/.fabrica/local/keep.yml @carol
",
        );

        let a = file.evaluate_path(".fabrica/config.yml");
        assert_eq!(a.owners, vec!["@alice"]);
        assert_eq!(a.matched_line, Some(1));
        assert!(!a.overridden_by_reset);

        let b = file.evaluate_path("crates/fabrica-core/prompts/review.md");
        assert_eq!(b.owners, vec!["@bob"]);
        assert_eq!(b.matched_line, Some(2));

        let c = file.evaluate_path(".fabrica/local/temp.yml");
        assert!(!c.is_owned());
        assert!(c.overridden_by_reset);
        assert_eq!(c.matched_line, Some(3));

        let d = file.evaluate_path(".fabrica/local/keep.yml");
        assert_eq!(d.owners, vec!["@carol"]);
        assert_eq!(d.matched_line, Some(4));
        assert!(!d.overridden_by_reset);
    }

    #[test]
    fn verify_parity_fails_closed_on_intersecting_indeterminate_rule_in_both_orders() {
        let reserved = strings(&[".fabrica/**", ".github/CODEOWNERS"]);

        // Order 1: full coverage first, then intersecting indeterminate owned rule.
        let order_after = CodeownersFile::parse(
            "\
/.github/CODEOWNERS @alice
/.fabrica/ @alice
/.fabrica/*/config.yml @bob
",
        );
        let report_after = verify_codeowners_parity(&order_after, &reserved, None, &[]);
        assert!(!report_after.is_structurally_covered());
        assert!(report_after.diagnostics.iter().any(|d| matches!(
            d,
            ParityDiagnostic::IndeterminateCoverage {
                reserved_pattern,
                triggering_patterns,
                ..
            } if reserved_pattern == ".fabrica/**"
                && triggering_patterns == &vec!["/.fabrica/*/config.yml".to_string()]
        )));

        // Order 2: intersecting indeterminate owned rule first, then full coverage.
        let order_before = CodeownersFile::parse(
            "\
/.github/CODEOWNERS @alice
/.fabrica/*/config.yml @bob
/.fabrica/ @alice
",
        );
        let report_before = verify_codeowners_parity(&order_before, &reserved, None, &[]);
        assert!(!report_before.is_structurally_covered());
        assert!(report_before.diagnostics.iter().any(|d| matches!(
            d,
            ParityDiagnostic::IndeterminateCoverage {
                reserved_pattern,
                triggering_patterns,
                ..
            } if reserved_pattern == ".fabrica/**"
                && triggering_patterns == &vec!["/.fabrica/*/config.yml".to_string()]
        )));

        // Provably-disjoint indeterminate rules (including deeper literal prefixes under `.github/`)
        // remain exempted.
        let disjoint = CodeownersFile::parse(
            "\
/.github/CODEOWNERS @alice
/.fabrica/ @alice
/.github/other/*/file.yml @bob
/docs/*/secret @carol
",
        );
        let report_disjoint = verify_codeowners_parity(&disjoint, &reserved, None, &[]);
        assert!(
            report_disjoint.is_structurally_covered(),
            "disjoint indeterminate rules should not fail parity: {:?}",
            report_disjoint.diagnostics
        );
    }

    #[test]
    fn identical_basename_glob_matches_identically_when_restoring_ownerless_reset() {
        let file = CodeownersFile::parse(
            "\
/.github/CODEOWNERS @alice
/.fabrica/ @alice
*.tmp
*.tmp @bob
",
        );
        let reserved = strings(&[".fabrica/**", ".github/CODEOWNERS"]);
        let tracked = strings(&[
            ".github/CODEOWNERS",
            ".fabrica/config.yml",
            ".fabrica/cache.tmp",
            ".fabrica/cache.tmp/file.yml",
        ]);

        let report = verify_codeowners_parity(&file, &reserved, Some(&tracked), &[]);
        assert!(
            report.is_structurally_covered(),
            "complete restoration with identical basename glob must pass: {:?}",
            report.diagnostics
        );
        assert_eq!(report.corroborated_reserved_files, 4);

        // Both the matching file and a descendant of a directory whose name matches `*.tmp`
        // must evaluate as owned.
        let direct = file.evaluate_path(".fabrica/cache.tmp");
        assert_eq!(direct.owners, vec!["@bob"]);
        assert_eq!(direct.matched_line, Some(4));

        let descendant = file.evaluate_path(".fabrica/cache.tmp/file.yml");
        assert!(descendant.is_owned());
        assert_eq!(descendant.owners, vec!["@alice"]);
        assert_eq!(descendant.matched_line, Some(2));
        assert!(!descendant.overridden_by_reset);

        // Conversely, an owned basename glob `*.fabrica @alice` must NOT falsely cover `.fabrica/**`.
        let bogus_cover = CodeownersFile::parse(
            "\
/.github/CODEOWNERS @alice
*.fabrica @alice
",
        );
        let bogus_report = verify_codeowners_parity(&bogus_cover, &reserved, None, &[]);
        assert!(!bogus_report.is_structurally_covered());
        assert!(bogus_report.diagnostics.iter().any(|d| matches!(
            d,
            ParityDiagnostic::UncoveredReservedPath { reserved_pattern, .. }
                if reserved_pattern == ".fabrica/**"
        )));
    }

    #[test]
    fn escaped_wildcards_remain_literal_in_parser_verifier_and_path_evaluation() {
        let content = "\
/.github/CODEOWNERS @alice
\\*.md @alice
\\* @alice
/.fabrica/\\*\\* @alice
";
        let file = CodeownersFile::parse(content);
        assert!(file.anomalies.is_empty(), "anomalies: {:?}", file.anomalies);
        // Escaped `\*` must NOT be treated as a catch-all rule.
        assert!(!file.rules[2].is_catch_all);

        // Structural verification: `\*.md @alice` does NOT cover reserved `*.md`, and
        // `/.fabrica/\*\* @alice` does NOT cover `.fabrica/**`.
        let reserved = strings(&[".github/CODEOWNERS", "*.md", ".fabrica/**"]);
        let tracked = strings(&[
            ".github/CODEOWNERS",
            "README.md",
            "*.md",
            ".fabrica/config.yml",
            ".fabrica/**",
        ]);
        let report = verify_codeowners_parity(&file, &reserved, Some(&tracked), &[]);
        assert!(!report.is_structurally_covered());
        assert!(report.diagnostics.iter().any(|d| matches!(
            d,
            ParityDiagnostic::UncoveredReservedPath { reserved_pattern, .. }
                if reserved_pattern == "*.md"
        )));
        assert!(report.diagnostics.iter().any(|d| matches!(
            d,
            ParityDiagnostic::UncoveredReservedPath { reserved_pattern, .. }
                if reserved_pattern == ".fabrica/**"
        )));
        assert!(report.diagnostics.iter().any(|d| matches!(
            d,
            ParityDiagnostic::UncoveredTrackedFile { path, .. } if path == "README.md"
        )));
        assert!(report.diagnostics.iter().any(|d| matches!(
            d,
            ParityDiagnostic::UncoveredTrackedFile { path, .. } if path == ".fabrica/config.yml"
        )));

        // Concrete evaluation: escaped stars match only literal `*`, never arbitrary chars.
        assert!(!file.evaluate_path("README.md").is_owned());
        assert_eq!(file.evaluate_path("*.md").owners, vec!["@alice"]);
        assert!(!file.evaluate_path(".fabrica/config.yml").is_owned());
        assert_eq!(file.evaluate_path(".fabrica/**").owners, vec!["@alice"]);

        // Fallback regex evaluation also preserves escaped wildcards as literals.
        let fallback_file = CodeownersFile::parse("/crates/*/file\\*.md @bob\n");
        assert!(
            fallback_file.anomalies.is_empty(),
            "anomalies: {:?}",
            fallback_file.anomalies
        );
        assert!(
            !fallback_file
                .evaluate_path("crates/core/file1.md")
                .is_owned()
        );
        assert_eq!(
            fallback_file.evaluate_path("crates/core/file*.md").owners,
            vec!["@bob"]
        );

        // Escaped path separator `\/` is rejected as unsupported pattern syntax.
        let bad_escape = CodeownersFile::parse("/.fabrica/a\\/b @alice\n");
        assert!(bad_escape.anomalies.iter().any(|a| matches!(
            a,
            CodeownersSyntaxAnomaly::UnsupportedPatternSyntax { line: 1, .. }
        )));
    }

    #[test]
    fn translation_render_and_sync_reject_embedded_line_breaks_tabs_and_control_chars() {
        let bad_inputs = [
            "policy\narchive",
            "policy\narchive/**",
            "policy\r\narchive/**",
            "policy\rarchive/**",
            "policy\tarchive/**",
            "policy\x00archive/**",
        ];
        let owners = strings(&["@alice"]);
        let existing = "\
# fabrica:codeowners:start
/.fabrica/ @old
# fabrica:codeowners:end
";

        for bad in bad_inputs {
            assert!(
                matches!(
                    translate_glob_to_codeowners(bad),
                    Err(PatternTranslationError::UnrepresentableCharacter { .. })
                ),
                "expected UnrepresentableCharacter for {bad:?}"
            );
            assert!(
                matches!(
                    render_managed_codeowners_block(&[bad.to_string()], &owners),
                    Err(CodeownersBlockError::PatternTranslation(
                        PatternTranslationError::UnrepresentableCharacter { .. }
                    ))
                ),
                "expected render failure for {bad:?}"
            );
            assert!(
                matches!(
                    sync_managed_codeowners_block(existing, &[bad.to_string()], &owners),
                    Err(CodeownersBlockError::PatternTranslation(
                        PatternTranslationError::UnrepresentableCharacter { .. }
                    ))
                ),
                "expected sync failure for {bad:?}"
            );
        }
    }

    #[test]
    fn parity_report_serde_json_round_trips_syntax_anomalies_and_regular_diagnostics() {
        let report = CodeownersParityReport {
            diagnostics: vec![
                ParityDiagnostic::SyntaxAnomaly {
                    anomaly: CodeownersSyntaxAnomaly::BotOwner {
                        line: 2,
                        owner: "@octo-agent-carlos[bot]".to_string(),
                    },
                },
                ParityDiagnostic::SyntaxAnomaly {
                    anomaly: CodeownersSyntaxAnomaly::CatchAllRule {
                        line: 5,
                        pattern: "*".to_string(),
                    },
                },
                ParityDiagnostic::MissingConfigSelfProtection,
                ParityDiagnostic::UncoveredByOverride {
                    reserved_pattern: ".fabrica/**".to_string(),
                    override_line: 7,
                    override_pattern: "/.fabrica/public/".to_string(),
                    witness_path: Some(".fabrica/public/a".to_string()),
                },
            ],
            corroborated_reserved_files: 3,
        };

        let json_str = serde_json::to_string(&report).expect("serialize report to JSON string");
        let round_tripped_str: CodeownersParityReport =
            serde_json::from_str(&json_str).expect("deserialize report from JSON string");
        assert_eq!(round_tripped_str, report);

        let json_val = serde_json::to_value(&report).expect("serialize report to JSON Value");
        assert_eq!(json_val["diagnostics"][0]["kind"], "syntax_anomaly");
        assert_eq!(json_val["diagnostics"][0]["anomaly"]["kind"], "bot_owner");
        assert_eq!(
            json_val["diagnostics"][2]["kind"],
            "missing_config_self_protection"
        );
        let round_tripped_val: CodeownersParityReport =
            serde_json::from_value(json_val).expect("deserialize report from JSON Value");
        assert_eq!(round_tripped_val, report);
    }
}
