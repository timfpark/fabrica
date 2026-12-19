/// A `CommonMark` §4.5 fenced code block opening delimiter (``'`'`` or `'~'`, length `>= 3`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MarkdownFence {
    marker: u8,
    min_len: usize,
}

impl MarkdownFence {
    /// Reads just the delimiter run; callers decide which indentation and info strings are valid.
    pub(crate) fn from_prefix(line: &str) -> Option<Self> {
        let &marker = line.as_bytes().first()?;
        if !matches!(marker, b'`' | b'~') {
            return None;
        }
        let min_len = line.bytes().take_while(|&byte| byte == marker).count();
        (min_len >= 3).then_some(Self { marker, min_len })
    }

    /// Returns the fence marker character (``'`'`` or `'~'`).
    pub const fn marker(self) -> char {
        self.marker as char
    }

    /// Returns the opening fence delimiter length (`>= 3`).
    pub const fn min_len(self) -> usize {
        self.min_len
    }

    /// Returns `true` if `line` is a valid `CommonMark` §4.5 closing fence for `self`.
    pub fn is_closed_by(self, line: &str) -> bool {
        is_closing_fence(line, self)
    }
}

pub(crate) fn backtick_fence_len(code: &str) -> usize {
    let longest = code.split(|ch| ch != '`').map(str::len).max().unwrap_or(0);
    3.max(longest + 1)
}

/// Detects a `CommonMark` §4.5 opening code fence on a single line.
///
/// Enforces:
/// - At most 3 leading ASCII spaces (`4+` spaces or a leading tab is an indented code block).
/// - A sequence of at least 3 consecutive backticks (``'`'``) or tildes (`'~'`).
/// - For backtick fences, the info string following the opening backticks must not contain
///   any backtick characters.
pub fn detect_opening_fence(line: &str) -> Option<MarkdownFence> {
    let bytes = line.trim_end_matches(['\r', '\n']).as_bytes();
    let mut i = 0;
    while i < bytes.len() && i < 3 && bytes[i] == b' ' {
        i += 1;
    }
    let fence = MarkdownFence::from_prefix(&line[i..])?;
    // CommonMark §4.5: backtick code fence info strings cannot contain backticks.
    if fence.marker == b'`' && bytes[i + fence.min_len..].contains(&b'`') {
        return None;
    }
    Some(fence)
}

/// Returns `true` when `line` is a `CommonMark` §4.5 closing code fence matching `fence`.
///
/// Enforces:
/// - At most 3 leading ASCII spaces.
/// - At least `fence.min_len()` consecutive occurrences of `fence.marker()`.
/// - Only optional ASCII spaces or tabs after the closing delimiter.
pub fn is_closing_fence(line: &str, fence: MarkdownFence) -> bool {
    let bytes = line.trim_end_matches(['\r', '\n']).as_bytes();
    let mut i = 0;
    while i < bytes.len() && i < 3 && bytes[i] == b' ' {
        i += 1;
    }
    let start = i;
    while i < bytes.len() && bytes[i] == fence.marker {
        i += 1;
    }
    let len = i - start;
    if len < fence.min_len {
        return false;
    }
    bytes[i..].iter().all(|&b| b == b' ' || b == b'\t')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opening_fence_enforces_commonmark_indentation_and_length() {
        assert_eq!(detect_opening_fence("``"), None);
        assert_eq!(detect_opening_fence("~~"), None);
        assert_eq!(detect_opening_fence("    ```rust"), None);
        assert_eq!(detect_opening_fence("    ~~~"), None);
        assert_eq!(detect_opening_fence("\t```rust"), None);
        assert_eq!(detect_opening_fence("  \t```rust"), None);

        let f0 = detect_opening_fence("```rust\r\n").unwrap();
        assert_eq!(f0.marker(), '`');
        assert_eq!(f0.min_len(), 3);

        let f3 = detect_opening_fence("   ~~~~markdown").unwrap();
        assert_eq!(f3.marker(), '~');
        assert_eq!(f3.min_len(), 4);
    }

    #[test]
    fn opening_fence_rejects_backticks_in_backtick_info_string_only() {
        assert_eq!(detect_opening_fence("```json``` blocks"), None);
        assert_eq!(detect_opening_fence("   ```foo`bar"), None);

        // CommonMark §4.5 allows backticks and tildes inside tilde fence info strings.
        let tilde = detect_opening_fence("~~~ foo`bar ~~~").unwrap();
        assert_eq!(tilde.marker(), '~');
        assert_eq!(tilde.min_len(), 3);
    }

    #[test]
    fn closing_fence_enforces_commonmark_matching_rules() {
        let fence = detect_opening_fence("````rust").unwrap();
        assert!(!fence.is_closed_by("```"));
        assert!(!fence.is_closed_by("~~~~"));
        assert!(!fence.is_closed_by("    ````"));
        assert!(!fence.is_closed_by("\t````"));
        assert!(!fence.is_closed_by("```` rust"));
        assert!(fence.is_closed_by("````"));
        assert!(fence.is_closed_by("   ````` \t\r\n"));
    }
}
