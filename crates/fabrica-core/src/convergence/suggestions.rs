use crate::markdown::{MarkdownFence, detect_opening_fence};
use crate::marker::{
    format_suggestion_marker, has_unclosed_html_comment, is_candidate_fabrica_comment,
};
use crate::secret::SecretRedactor;

fn is_suggestion(line: &str, fence: MarkdownFence) -> bool {
    fence.marker() == '`'
        && line.trim_start_matches(' ')[fence.min_len()..]
            .split_whitespace()
            .next()
            .is_some_and(|token| token.eq_ignore_ascii_case("suggestion"))
}

/// Keep model-authored examples inert and close fences before appending runner content.
pub fn sanitize_review_prose(prose: &str) -> String {
    let normalized = prose.replace("\r\n", "\n").replace('\r', "\n");
    let mut result = String::with_capacity(normalized.len());
    let mut active: Option<MarkdownFence> = None;
    for line in normalized.split_inclusive('\n') {
        if let Some(fence) = active {
            if fence.is_closed_by(line) {
                active = None;
            }
        } else if let Some(fence) = detect_opening_fence(line) {
            active = Some(fence);
            if is_suggestion(line, fence) {
                let indent = line.len() - line.trim_start_matches(' ').len();
                result.push_str(&line[..indent + fence.min_len()]);
                result.push_str("text");
                if line.ends_with('\n') {
                    result.push('\n');
                }
                continue;
            }
        } else {
            let trimmed = line.trim_start_matches(' ');
            // An open HTML comment can hide a fence from the marker parser, making
            // an apparent code example executable or swallowing the runner's marker.
            if has_unclosed_html_comment(line) {
                result.push_str(&line.replace("<!--", "&lt;!--"));
                continue;
            }
            if line.len() - trimmed.len() <= 3 && is_candidate_fabrica_comment(trimmed) {
                result.push_str(&line.replacen("<!--", "&lt;!--", 1));
                continue;
            }
        }
        result.push_str(line);
    }
    if let Some(fence) = active {
        if !result.ends_with('\n') {
            result.push('\n');
        }
        result.extend(std::iter::repeat_n(fence.marker(), fence.min_len()));
    }
    result
}

pub(super) fn render_review_prose(prose: &str) -> String {
    let sanitized = sanitize_review_prose(prose.trim());
    // A badge or bullet on the opening line would turn a fence into inline prose.
    let separator = if sanitized
        .lines()
        .next()
        .and_then(detect_opening_fence)
        .is_some()
    {
        '\n'
    } else {
        ' '
    };
    format!("{separator}{sanitized}")
}

fn suggestion_fence_len(code: &str) -> Option<usize> {
    let longest = code.split(|ch| ch != '`').map(str::len).max().unwrap_or(0);
    (longest < 16).then_some(3.max(longest + 1))
}

/// Wrap an LF-normalized replacement without allowing any payload line to close the fence.
pub fn format_github_suggestion_block(normalized: &str) -> Option<String> {
    let ticks = "`".repeat(suggestion_fence_len(normalized)?);
    let fence = detect_opening_fence(&ticks)?;
    debug_assert!(!normalized.lines().any(|line| fence.is_closed_by(line)));
    Some(format!("{ticks}suggestion\n{normalized}\n{ticks}"))
}

/// A replacement checked against the original LF-joined lines at the reviewed head.
pub struct ValidatedReviewSuggestion {
    pub(super) marker: String,
    pub(super) block: String,
}

impl ValidatedReviewSuggestion {
    pub fn validate(
        head: &str,
        start: u32,
        end: u32,
        original: &str,
        replacement: &str,
        redactor: &SecretRedactor,
    ) -> Result<Self, &'static str> {
        let lf = replacement.replace("\r\n", "\n");
        let code = lf.strip_suffix('\n').unwrap_or(&lf);
        if code.is_empty() {
            return Err("empty_replacement");
        }
        if code == original {
            return Err("noop_replacement");
        }
        if code.len() > 4096 || code.split('\n').count() > 40 {
            return Err("payload_too_large");
        }
        if code
            .bytes()
            .any(|b| b.is_ascii_control() && !matches!(b, b'\t' | b'\n'))
        {
            return Err("control_char_or_excessive_backticks");
        }
        let mut lines = code.lines();
        let wrapped = lines
            .next()
            .and_then(detect_opening_fence)
            .is_some_and(|fence| {
                lines
                    .next_back()
                    .is_some_and(|last| fence.is_closed_by(last))
            });
        if wrapped || code.lines().any(|line| line.starts_with("@@ ")) {
            return Err("malformed_diff_or_fence_wrapper");
        }
        // Never sign a payload that would change during final comment redaction.
        if redactor.redact(code) != code {
            return Err("redacted_replacement");
        }
        let block =
            format_github_suggestion_block(code).ok_or("control_char_or_excessive_backticks")?;
        let marker = format_suggestion_marker(head, start, end, code)
            .map_err(|_| "invalid_suggestion_marker")?;
        Ok(Self { marker, block })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitHubSuggestionBlock {
    /// One-based opening and closing fence lines, inclusive.
    pub start_line: usize,
    pub end_line: usize,
    /// LF-normalized replacement, excluding the newline separating it from the closing fence.
    pub code: String,
}

impl GitHubSuggestionBlock {
    /// Recheck ADR 0022 payload bounds even when the peer's marker hash matches.
    pub(crate) fn is_bounded_replacement(&self) -> bool {
        let code = &self.code;
        !code.is_empty()
            && code.len() <= 4096
            && code.split('\n').count() <= 40
            && !code
                .bytes()
                .any(|b| b.is_ascii_control() && !matches!(b, b'\t' | b'\n'))
            && suggestion_fence_len(code).is_some()
            && !code.lines().any(|line| super::DIFF_HUNK_RE.is_match(line))
            && !code
                .lines()
                .next()
                .and_then(detect_opening_fence)
                .is_some_and(|fence| {
                    code.lines()
                        .next_back()
                        .is_some_and(|last| fence.is_closed_by(last))
                })
    }
}

/// Only closed, top-level backtick suggestions are actionable. Quoted lines never
/// open or close a top-level fence under the shared `CommonMark` indentation rules.
pub fn extract_github_suggestion_blocks(body: &str) -> Vec<GitHubSuggestionBlock> {
    let mut blocks = Vec::new();
    let mut lines = body.lines().enumerate();
    while let Some((start, line)) = lines.next() {
        let Some(fence) = detect_opening_fence(line) else {
            continue;
        };
        let suggestion = is_suggestion(line, fence);
        let mut code = Vec::new();
        for (end, inner) in lines.by_ref() {
            if fence.is_closed_by(inner) {
                if suggestion {
                    blocks.push(GitHubSuggestionBlock {
                        start_line: start + 1,
                        end_line: end + 1,
                        code: code.join("\n"),
                    });
                }
                break;
            }
            if suggestion {
                code.push(inner);
            }
        }
    }
    blocks
}

/// An inclusive one-based range in the original file and its normalized LF replacement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineSuggestion<'a> {
    pub start_line: u32,
    pub end_line: u32,
    pub replacement: &'a str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum LineSuggestionError {
    #[error("invalid suggestion line range")]
    InvalidRange,
    #[error("overlapping suggestion ranges")]
    Overlap,
    #[error("empty suggestion replacement")]
    Empty,
    #[error("suggestion does not change the target lines")]
    NoChange,
}

/// Apply one file's edits bottom-to-top, retaining untouched bytes and EOF newline state.
pub fn apply_line_suggestions(
    original: &str,
    edits: &[LineSuggestion<'_>],
) -> Result<String, LineSuggestionError> {
    let mut offsets = vec![0];
    for line in original.split_inclusive('\n') {
        offsets.push(offsets.last().unwrap() + line.len());
    }
    let mut edits = edits.to_vec();
    edits.sort_unstable_by_key(|edit| edit.start_line);
    let mut result = original.to_owned();
    let mut next_start = offsets.len();
    for edit in edits.into_iter().rev() {
        let start = edit.start_line as usize;
        let end = edit.end_line as usize;
        if start == 0 || start > end || end >= offsets.len() {
            return Err(LineSuggestionError::InvalidRange);
        }
        if end >= next_start {
            return Err(LineSuggestionError::Overlap);
        }
        if edit.replacement.is_empty() {
            return Err(LineSuggestionError::Empty);
        }
        next_start = start;
        let from = offsets[start - 1];
        let slice = &original[from..offsets[end]];
        let content = slice
            .strip_suffix("\r\n")
            .or_else(|| slice.strip_suffix('\n'))
            .unwrap_or(slice);
        if content.replace("\r\n", "\n") == edit.replacement {
            return Err(LineSuggestionError::NoChange);
        }
        let eol = if slice.contains("\r\n")
            || (!slice.contains('\n') && original[..from].ends_with("\r\n"))
        {
            "\r\n"
        } else {
            "\n"
        };
        result.replace_range(
            from..from + content.len(),
            &edit.replacement.replace('\n', eol),
        );
    }
    Ok(result)
}
