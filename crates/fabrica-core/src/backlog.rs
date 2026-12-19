use crate::backlog_lock::LockPurpose;
use crate::markdown::{MarkdownFence, detect_opening_fence};
use crate::secret::SecretRedactor;
use crate::telemetry::{BacklogCapability, BacklogCapabilityUnavailableFields, RepoOwnerType};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::{self, Write as _};
use std::str::FromStr;
use url::Url;

pub const BACKLOG_START_MARKER: &str = "<!-- fabrica:backlog:start -->";
pub const BACKLOG_END_MARKER: &str = "<!-- fabrica:backlog:end -->";
pub const MAX_AGENT_OUTCOME_CHARS: usize = 200;

/// GitHub owner namespace for a Projects v2 backlog target (ADR 0019 Section 6).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "type", content = "login", rename_all = "snake_case")]
pub enum ProjectOwner {
    Organization(String),
    User(String),
}

impl ProjectOwner {
    pub fn login(&self) -> &str {
        match self {
            Self::Organization(login) | Self::User(login) => login,
        }
    }

    pub const fn owner_type_str(&self) -> &'static str {
        match self {
            Self::Organization(_) => "Organization",
            Self::User(_) => "User",
        }
    }
}

impl fmt::Display for ProjectOwner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Organization(login) => write!(f, "org/{login}"),
            Self::User(login) => write!(f, "user/{login}"),
        }
    }
}

/// Backend-agnostic backlog target passed to [`crate::agent::BacklogPort`] (ADR 0019 Section 6).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BacklogTarget {
    Issue { issue_number: u64 },
    ProjectV2 { owner: ProjectOwner, number: u64 },
}

impl BacklogTarget {
    /// Returns the central Backlog Issue number when targeting the Markdown issue backend.
    pub const fn issue_number(&self) -> Option<u64> {
        match self {
            Self::Issue { issue_number } => Some(*issue_number),
            Self::ProjectV2 { .. } => None,
        }
    }

    /// Returns the canonical NDJSON telemetry key/value pair identifying this backlog target so
    /// backend-agnostic callers do not match on target variants.
    pub const fn telemetry_field(&self) -> (&'static str, u64) {
        match self {
            Self::Issue { issue_number } => ("backlog_issue", *issue_number),
            Self::ProjectV2 { number, .. } => ("project_number", *number),
        }
    }

    /// Inserts the canonical NDJSON telemetry field identifying this backlog target into `fields`.
    pub fn insert_telemetry_fields(&self, fields: &mut serde_json::Map<String, serde_json::Value>) {
        let (key, value) = self.telemetry_field();
        fields.insert(key.to_string(), serde_json::Value::from(value));
    }
}

impl fmt::Display for BacklogTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Issue { issue_number } => write!(f, "issue #{issue_number}"),
            Self::ProjectV2 { owner, number } => write!(f, "project_v2 {owner}#{number}"),
        }
    }
}

/// Configured prerequisite dependency source for Stage 1 Tier 3 evaluation (ADR 0019 Section 3).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DependencySource {
    #[default]
    Merged,
    Table,
    Native,
}

impl DependencySource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Merged => "merged",
            Self::Table => "table",
            Self::Native => "native",
        }
    }
}

impl fmt::Display for DependencySource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Error returned when parsing an invalid [`DependencySource`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unsupported dependency_source '{0}' (expected one of: merged, table, native)")]
pub struct InvalidDependencySourceError(pub String);

impl FromStr for DependencySource {
    type Err = InvalidDependencySourceError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "merged" => Ok(Self::Merged),
            "table" => Ok(Self::Table),
            "native" => Ok(Self::Native),
            other => Err(InvalidDependencySourceError(other.to_string())),
        }
    }
}

/// Normalized reference to a prerequisite from either Markdown table cells or native GitHub
/// `blockedBy` relationships (ADR 0019 Section 3 & Section 6).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrerequisiteRef {
    LocalIssue(u64),
    CrossRepoIssue { repo: String, number: u64 },
    InaccessibleCrossRepo { count: usize },
}

impl fmt::Display for PrerequisiteRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LocalIssue(number) => write!(f, "#{number}"),
            Self::CrossRepoIssue { repo, number } => write!(f, "{repo}#{number}"),
            Self::InaccessibleCrossRepo { count } => {
                write!(f, "inaccessible_cross_repo({count})")
            }
        }
    }
}

pub const OUTCOME_IN_PROGRESS: &str = "In progress";
pub const OUTCOME_NEEDS_CLARIFICATION: &str = "Needs clarification";
pub const OUTCOME_ALREADY_RESOLVED: &str = "Appears already resolved";
pub const OUTCOME_TOO_COMPLEX: &str = "Too complex; needs decomposition";
pub const OUTCOME_NEEDS_HUMAN: &str = "Needs human";
pub const OUTCOME_BLOCKED_ON_PREREQUISITES: &str = "Blocked on prerequisites";
pub const OUTCOME_READY_FOR_IMPLEMENTATION: &str = "Ready for implementation";

pub fn outcome_pr_awaiting_checks_review(pr_number: u64) -> String {
    format!("PR #{pr_number} awaiting checks/review")
}

pub fn outcome_ready_for_human_merge(pr_number: u64) -> String {
    format!("Ready for human merge: PR #{pr_number}")
}

pub fn outcome_stale_handoff(pr_number: u64) -> String {
    format!("Human merge blocked: PR #{pr_number} needs base sync")
}

/// Document line ending preserved verbatim across surgical patches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineEnding {
    Lf,
    Crlf,
}

impl LineEnding {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Lf => "\n",
            Self::Crlf => "\r\n",
        }
    }
}

/// Fatal table-level schema error (`backlog.schema_error`).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BacklogSchemaError {
    #[error("mismatched backlog boundary markers: {details}")]
    MismatchedBoundaryMarkers { details: String },

    #[error("no backlog table containing all six required columns was found")]
    MissingBacklogTable { details: String },

    #[error("multiple ambiguous backlog tables ({count}) found without boundary markers")]
    MultipleBacklogTables { count: usize, details: String },

    #[error("duplicate required column '{column}' in backlog table header")]
    DuplicateRequiredColumn { column: String, details: String },

    #[error("missing required column(s) in backlog table header: {details}")]
    MissingRequiredColumn { details: String },

    #[error("invalid GFM delimiter row beneath backlog table header: {details}")]
    InvalidSeparatorRow { details: String },
}

impl BacklogSchemaError {
    pub const fn reason_code(&self) -> &'static str {
        match self {
            Self::MismatchedBoundaryMarkers { .. } => "mismatched_boundary_markers",
            Self::MissingBacklogTable { .. } => "missing_backlog_table",
            Self::MultipleBacklogTables { .. } => "multiple_backlog_tables",
            Self::DuplicateRequiredColumn { .. } => "duplicate_required_column",
            Self::MissingRequiredColumn { .. } => "missing_required_column",
            Self::InvalidSeparatorRow { .. } => "invalid_separator_row",
        }
    }

    pub fn details(&self) -> &str {
        match self {
            Self::MismatchedBoundaryMarkers { details }
            | Self::MissingBacklogTable { details }
            | Self::MultipleBacklogTables { details, .. }
            | Self::DuplicateRequiredColumn { details, .. }
            | Self::MissingRequiredColumn { details }
            | Self::InvalidSeparatorRow { details } => details,
        }
    }
}

/// Recoverable row-level defect (`backlog.row_malformed`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RowMalformedReason {
    WrongCellCount {
        expected: usize,
        actual: usize,
    },
    InvalidIssueNumber,
    WorkItemIssueMismatch {
        row_issue: u64,
        work_item_issue: u64,
    },
    InvalidOwner,
    InvalidPrerequisite {
        raw: String,
    },
    DuplicateIssueNumber {
        issue_number: u64,
    },
}

impl RowMalformedReason {
    pub const fn reason_code(&self) -> &'static str {
        match self {
            Self::WrongCellCount { .. } => "wrong_cell_count",
            Self::InvalidIssueNumber => "invalid_issue_number",
            Self::WorkItemIssueMismatch { .. } => "work_item_issue_mismatch",
            Self::InvalidOwner => "invalid_owner",
            Self::InvalidPrerequisite { .. } => "invalid_prerequisite",
            Self::DuplicateIssueNumber { .. } => "duplicate_issue_number",
        }
    }
}

/// Column index mapping resolved dynamically by header name (ADR 0004 Section 1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BacklogColumnMap {
    pub column_count: usize,
    pub issue_number: usize,
    pub work_item: usize,
    pub subsystems: usize,
    pub owner: usize,
    pub outcome: usize,
    pub prerequisite: usize,
}

/// Exact byte span of a raw cell inside the original Markdown string (between pipes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawCellSpan {
    pub raw_start: usize,
    pub raw_end: usize,
}

/// Exact line framing metadata enabling byte-for-byte surgical row patches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawRowSpan {
    /// 0-based index among data rows in the backlog table.
    pub row_index: usize,
    /// 1-based line number in the Backlog Issue document.
    pub line_number: usize,
    /// Byte offset of start of this line.
    pub line_start: usize,
    /// Byte offset of end of line content (excluding `\r\n` or `\n`).
    pub content_end: usize,
    /// Byte offset immediately after this line's terminator (or EOF).
    pub line_end: usize,
    pub leading_ws_end: usize,
    pub trailing_ws_start: usize,
    pub has_leading_pipe: bool,
    pub has_trailing_pipe: bool,
    pub cells: Vec<RawCellSpan>,
}

/// Parsed fields for a valid backlog data row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidBacklogRow {
    pub issue_number: u64,
    pub work_item: String,
    pub subsystems: Vec<String>,
    /// Normalized GitHub login (without backticks or `@`) when assigned, or `None` when unclaimed.
    pub owner: Option<String>,
    pub outcome: String,
    pub prerequisites: Vec<u64>,
}

/// Malformed row metadata retained alongside raw line spans so untouched rows stay verbatim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MalformedBacklogRow {
    pub raw_issue: String,
    pub parsed_issue_number: Option<u64>,
    pub reason: RowMalformedReason,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BacklogRowKind {
    Valid(ValidBacklogRow),
    Malformed(MalformedBacklogRow),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BacklogRow {
    pub raw: RawRowSpan,
    /// Independently parsed `Owner` cell used for ADR 0004 CONWIP accounting even on malformed rows.
    pub conwip_owner: Option<String>,
    pub kind: BacklogRowKind,
}

impl BacklogRow {
    pub fn as_valid(&self) -> Option<&ValidBacklogRow> {
        match &self.kind {
            BacklogRowKind::Valid(v) => Some(v),
            BacklogRowKind::Malformed(_) => None,
        }
    }

    pub fn as_malformed(&self) -> Option<&MalformedBacklogRow> {
        match &self.kind {
            BacklogRowKind::Malformed(m) => Some(m),
            BacklogRowKind::Valid(_) => None,
        }
    }

    pub fn parsed_issue_number(&self) -> Option<u64> {
        match &self.kind {
            BacklogRowKind::Valid(v) => Some(v.issue_number),
            BacklogRowKind::Malformed(m) => m.parsed_issue_number,
        }
    }
}

/// Parsed central Backlog Issue document retaining exact byte offsets for surgical patching.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BacklogDocument {
    pub line_ending: LineEnding,
    pub columns: BacklogColumnMap,
    pub header_line_start: usize,
    pub header_line_end: usize,
    pub separator_line_start: usize,
    pub separator_line_end: usize,
    pub table_start: usize,
    pub table_end: usize,
    pub rows: Vec<BacklogRow>,
}

impl BacklogDocument {
    /// Counts every data row (valid or malformed) with a parseable non-empty `Owner`
    /// toward `limits.max_active_backlog_items` per ADR 0004 Section 2.
    pub fn count_active_backlog_items(&self) -> usize {
        self.rows
            .iter()
            .filter(|row| row.conwip_owner.is_some())
            .count()
    }

    /// Iterates over valid rows in table priority order.
    pub fn valid_rows(&self) -> impl Iterator<Item = (&BacklogRow, &ValidBacklogRow)> {
        self.rows
            .iter()
            .filter_map(|row| row.as_valid().map(|v| (row, v)))
    }

    /// Extracts same-repo table prerequisite edges (`issue_number -> prerequisites`) from all
    /// parsed valid rows for [`detect_prerequisite_cycles`].
    pub fn prerequisite_edges(&self) -> BTreeMap<u64, Vec<u64>> {
        self.valid_rows()
            .map(|(_, row)| (row.issue_number, row.prerequisites.clone()))
            .collect()
    }

    /// Checks the candidate table together with any same-repository native blockers.
    pub fn verify_acyclic(&self, native_edges: &BTreeMap<u64, Vec<u64>>) -> Result<(), String> {
        if let Some(cycle) = detect_prerequisite_cycles(&self.prerequisite_edges(), native_edges)
            .values()
            .next()
        {
            return Err(format!("prerequisite cycle: {:?}", cycle.cycle_path));
        }
        Ok(())
    }

    /// Iterates over malformed rows in table order.
    pub fn malformed_rows(&self) -> impl Iterator<Item = (&BacklogRow, &MalformedBacklogRow)> {
        self.rows
            .iter()
            .filter_map(|row| row.as_malformed().map(|m| (row, m)))
    }

    /// Finds a row carrying `issue_number` (valid or malformed).
    pub fn find_row_by_issue(&self, issue_number: u64) -> Option<(usize, &BacklogRow)> {
        self.rows
            .iter()
            .enumerate()
            .find(|(_, row)| row.parsed_issue_number() == Some(issue_number))
    }

    /// Finds a valid row carrying `issue_number`.
    pub fn find_valid_row(
        &self,
        issue_number: u64,
    ) -> Option<(usize, &BacklogRow, &ValidBacklogRow)> {
        self.rows.iter().enumerate().find_map(|(idx, row)| {
            row.as_valid()
                .filter(|v| v.issue_number == issue_number)
                .map(|v| (idx, row, v))
        })
    }
}

#[derive(Debug, Clone, Copy)]
struct LineSpan {
    line_number: usize,
    line_start: usize,
    content_end: usize,
    line_end: usize,
    has_crlf: bool,
}

#[derive(Debug, Clone)]
struct RawPipeRow {
    leading_ws_end: usize,
    trailing_ws_start: usize,
    has_leading_pipe: bool,
    has_trailing_pipe: bool,
    cells: Vec<RawCellSpan>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum RequiredColumn {
    IssueNumber,
    WorkItem,
    Subsystems,
    Owner,
    Outcome,
    Prerequisite,
}

impl RequiredColumn {
    const fn canonical_name(self) -> &'static str {
        match self {
            Self::IssueNumber => "#",
            Self::WorkItem => "Work item",
            Self::Subsystems => "Subsystems",
            Self::Owner => "Owner",
            Self::Outcome => "Outcome",
            Self::Prerequisite => "Prerequisite",
        }
    }

    const ALL: [Self; 6] = [
        Self::IssueNumber,
        Self::WorkItem,
        Self::Subsystems,
        Self::Owner,
        Self::Outcome,
        Self::Prerequisite,
    ];
}

/// Parses a central Backlog Issue Markdown body per ADR 0004 Sections 1–3.
///
/// `repo` (for example `Some("timfpark/fabrica")`) enables same-repository validation
/// on Markdown issue links inside `Prerequisite` cells.
pub fn parse_backlog_document(
    raw: &str,
    repo: Option<&str>,
) -> Result<BacklogDocument, BacklogSchemaError> {
    let lines = split_lines_with_offsets(raw);
    let (ignored, start_markers, end_markers) = scan_fences_comments_and_markers(raw, &lines);

    let (active_start, active_end, has_markers) =
        resolve_active_slice(lines.len(), &start_markers, &end_markers)?;

    let mut matched_tables: Vec<(usize, usize, BacklogColumnMap)> = Vec::new();
    let mut partial_error: Option<BacklogSchemaError> = None;

    let mut idx = active_start;
    while idx < active_end {
        if ignored[idx] {
            idx += 1;
            continue;
        }

        let Some(header_row) = parse_pipe_row(raw, &lines[idx]) else {
            idx += 1;
            continue;
        };

        let header_eval = classify_header(raw, &header_row);
        if header_eval.distinct_count == 6 {
            if let Some(dup_col) = header_eval.duplicate_required {
                return Err(BacklogSchemaError::DuplicateRequiredColumn {
                    column: dup_col.canonical_name().to_string(),
                    details: format!(
                        "line {} contains duplicate required column '{}'",
                        lines[idx].line_number,
                        dup_col.canonical_name()
                    ),
                });
            }

            let sep_idx = idx + 1;
            if sep_idx >= active_end || ignored[sep_idx] {
                return Err(BacklogSchemaError::InvalidSeparatorRow {
                    details: format!(
                        "backlog table header on line {} is not followed by a delimiter row",
                        lines[idx].line_number
                    ),
                });
            }

            let Some(sep_row) = parse_pipe_row(raw, &lines[sep_idx]) else {
                return Err(BacklogSchemaError::InvalidSeparatorRow {
                    details: format!(
                        "line {} beneath backlog header is not a valid GFM delimiter row",
                        lines[sep_idx].line_number
                    ),
                });
            };

            if !is_valid_separator_row(raw, &sep_row, header_row.cells.len()) {
                return Err(BacklogSchemaError::InvalidSeparatorRow {
                    details: format!(
                        "line {} has {} delimiter cells (expected {}) or invalid delimiter syntax",
                        lines[sep_idx].line_number,
                        sep_row.cells.len(),
                        header_row.cells.len()
                    ),
                });
            }

            let col_map = header_eval.column_map.expect("all 6 columns mapped");
            matched_tables.push((idx, sep_idx, col_map));

            // Advance past all contiguous table data rows.
            idx = skip_table_data_rows(raw, &lines, &ignored, sep_idx + 1, active_end);
            continue;
        }

        // Check if this is an auxiliary table or a broken partial backlog table.
        let sep_idx = idx + 1;
        if sep_idx < active_end
            && !ignored[sep_idx]
            && let Some(sep_row) = parse_pipe_row(raw, &lines[sep_idx])
            && is_valid_separator_row(raw, &sep_row, header_row.cells.len())
        {
            if (has_markers && header_eval.distinct_count > 0) || header_eval.distinct_count >= 3 {
                if let Some(dup_col) = header_eval.duplicate_required {
                    partial_error.get_or_insert(BacklogSchemaError::DuplicateRequiredColumn {
                        column: dup_col.canonical_name().to_string(),
                        details: format!(
                            "line {} contains duplicate required column '{}'",
                            lines[idx].line_number,
                            dup_col.canonical_name()
                        ),
                    });
                } else {
                    let missing: Vec<&str> = RequiredColumn::ALL
                        .iter()
                        .filter(|c| !header_eval.present.contains(c))
                        .map(|c| c.canonical_name())
                        .collect();
                    partial_error.get_or_insert(BacklogSchemaError::MissingRequiredColumn {
                        details: format!(
                            "table on line {} is missing required column(s): {}",
                            lines[idx].line_number,
                            missing.join(", ")
                        ),
                    });
                }
            }
            idx = skip_table_data_rows(raw, &lines, &ignored, sep_idx + 1, active_end);
            continue;
        }

        idx += 1;
    }

    if matched_tables.is_empty() {
        if let Some(err) = partial_error {
            return Err(err);
        }
        return Err(BacklogSchemaError::MissingBacklogTable {
            details: if has_markers {
                "no valid backlog table found between fabrica:backlog boundary markers".to_string()
            } else {
                "no valid backlog table with all six required columns found in issue body"
                    .to_string()
            },
        });
    }

    if matched_tables.len() > 1 {
        return Err(BacklogSchemaError::MultipleBacklogTables {
            count: matched_tables.len(),
            details: format!(
                "found {} matching backlog tables; wrap the active table in {BACKLOG_START_MARKER} / {BACKLOG_END_MARKER}",
                matched_tables.len()
            ),
        });
    }

    let (header_idx, sep_idx, columns) = matched_tables[0];
    let header_line = lines[header_idx];
    let sep_line = lines[sep_idx];
    let line_ending = if header_line.has_crlf {
        LineEnding::Crlf
    } else {
        LineEnding::Lf
    };

    let data_end_idx = skip_table_data_rows(raw, &lines, &ignored, sep_idx + 1, active_end);
    let table_start = header_line.line_start;
    let table_end = if data_end_idx > sep_idx + 1 {
        lines[data_end_idx - 1].line_end
    } else {
        sep_line.line_end
    };

    let mut rows = Vec::with_capacity(data_end_idx.saturating_sub(sep_idx + 1));
    let mut issue_counts: HashMap<u64, usize> = HashMap::new();

    for (row_index, line_idx) in ((sep_idx + 1)..data_end_idx).enumerate() {
        let line = lines[line_idx];
        let parsed_pipe = parse_pipe_row(raw, &line)
            .expect("table data row already verified to contain an unescaped pipe");

        let raw_span = RawRowSpan {
            row_index,
            line_number: line.line_number,
            line_start: line.line_start,
            content_end: line.content_end,
            line_end: line.line_end,
            leading_ws_end: parsed_pipe.leading_ws_end,
            trailing_ws_start: parsed_pipe.trailing_ws_start,
            has_leading_pipe: parsed_pipe.has_leading_pipe,
            has_trailing_pipe: parsed_pipe.has_trailing_pipe,
            cells: parsed_pipe.cells,
        };

        let conwip_owner = raw_span
            .cells
            .get(columns.owner)
            .and_then(|span| parse_owner_cell(&read_cell(raw, *span)).ok().flatten());

        let raw_issue = raw_span
            .cells
            .get(columns.issue_number)
            .map_or_default(|span| read_cell(raw, *span));
        let parsed_issue_number = parse_issue_number_cell(&raw_issue);

        if let Some(num) = parsed_issue_number {
            *issue_counts.entry(num).or_insert(0) += 1;
        }

        let kind = parse_row_fields(
            raw,
            &raw_span,
            columns,
            &raw_issue,
            parsed_issue_number,
            repo,
        );

        rows.push(BacklogRow {
            raw: raw_span,
            conwip_owner,
            kind,
        });
    }

    // ADR 0004 Section 2: if issue #<n> appears in two or more rows, mark ALL rows carrying #<n>
    // as malformed with reason_code "duplicate_issue_number".
    for row in &mut rows {
        if let Some(num) = row.parsed_issue_number()
            && issue_counts.get(&num).copied().unwrap_or(0) >= 2
        {
            let raw_issue = row
                .raw
                .cells
                .get(columns.issue_number)
                .map_or_else(|| num.to_string(), |span| read_cell(raw, *span));
            row.kind = BacklogRowKind::Malformed(MalformedBacklogRow {
                raw_issue,
                parsed_issue_number: Some(num),
                reason: RowMalformedReason::DuplicateIssueNumber { issue_number: num },
            });
        }
    }

    Ok(BacklogDocument {
        line_ending,
        columns,
        header_line_start: header_line.line_start,
        header_line_end: header_line.line_end,
        separator_line_start: sep_line.line_start,
        separator_line_end: sep_line.line_end,
        table_start,
        table_end,
        rows,
    })
}

fn parse_row_fields(
    raw: &str,
    span: &RawRowSpan,
    columns: BacklogColumnMap,
    raw_issue: &str,
    parsed_issue_number: Option<u64>,
    repo: Option<&str>,
) -> BacklogRowKind {
    if span.cells.len() != columns.column_count {
        return BacklogRowKind::Malformed(MalformedBacklogRow {
            raw_issue: raw_issue.to_string(),
            parsed_issue_number,
            reason: RowMalformedReason::WrongCellCount {
                expected: columns.column_count,
                actual: span.cells.len(),
            },
        });
    }

    let Some(issue_number) = parsed_issue_number else {
        return BacklogRowKind::Malformed(MalformedBacklogRow {
            raw_issue: raw_issue.to_string(),
            parsed_issue_number: None,
            reason: RowMalformedReason::InvalidIssueNumber,
        });
    };

    let work_item = read_cell(raw, span.cells[columns.work_item]);
    if let Some(work_item_issue) = extract_leading_work_item_issue_number(&work_item)
        && work_item_issue != issue_number
    {
        return BacklogRowKind::Malformed(MalformedBacklogRow {
            raw_issue: raw_issue.to_string(),
            parsed_issue_number: Some(issue_number),
            reason: RowMalformedReason::WorkItemIssueMismatch {
                row_issue: issue_number,
                work_item_issue,
            },
        });
    }

    let owner_raw = read_cell(raw, span.cells[columns.owner]);
    let Ok(owner) = parse_owner_cell(&owner_raw) else {
        return BacklogRowKind::Malformed(MalformedBacklogRow {
            raw_issue: raw_issue.to_string(),
            parsed_issue_number: Some(issue_number),
            reason: RowMalformedReason::InvalidOwner,
        });
    };

    let prereq_raw = read_cell(raw, span.cells[columns.prerequisite]);
    let Ok(prerequisites) = parse_prerequisites(&prereq_raw, repo) else {
        return BacklogRowKind::Malformed(MalformedBacklogRow {
            raw_issue: raw_issue.to_string(),
            parsed_issue_number: Some(issue_number),
            reason: RowMalformedReason::InvalidPrerequisite { raw: prereq_raw },
        });
    };

    let subsystems = parse_subsystems_cell(&read_cell(raw, span.cells[columns.subsystems]));
    let outcome = read_cell(raw, span.cells[columns.outcome]);

    BacklogRowKind::Valid(ValidBacklogRow {
        issue_number,
        work_item,
        subsystems,
        owner,
        outcome,
        prerequisites,
    })
}

fn split_lines_with_offsets(raw: &str) -> Vec<LineSpan> {
    let mut lines = Vec::new();
    let bytes = raw.as_bytes();
    let mut pos = 0;
    let mut line_number = 1;

    while pos < bytes.len() {
        let line_start = pos;
        while pos < bytes.len() && bytes[pos] != b'\n' {
            pos += 1;
        }
        let has_lf = pos < bytes.len() && bytes[pos] == b'\n';
        let has_crlf = has_lf && pos > line_start && bytes[pos - 1] == b'\r';
        let content_end = if has_crlf { pos - 1 } else { pos };
        let line_end = if has_lf { pos + 1 } else { pos };

        lines.push(LineSpan {
            line_number,
            line_start,
            content_end,
            line_end,
            has_crlf,
        });

        pos = line_end;
        line_number += 1;
    }

    lines
}

fn scan_fences_comments_and_markers(
    raw: &str,
    lines: &[LineSpan],
) -> (Vec<bool>, Vec<usize>, Vec<usize>) {
    let mut ignored = vec![false; lines.len()];
    let mut start_markers = Vec::new();
    let mut end_markers = Vec::new();

    let mut active_fence: Option<MarkdownFence> = None;
    let mut in_html_comment = false;

    for (idx, line) in lines.iter().enumerate() {
        let text = &raw[line.line_start..line.content_end];

        if let Some(fence) = active_fence {
            ignored[idx] = true;
            if fence.is_closed_by(text) {
                active_fence = None;
            }
            continue;
        }

        if in_html_comment {
            ignored[idx] = true;
            if let Some(close_pos) = text.find("-->") {
                // Check if another unclosed comment starts later on the same line.
                let after = &text[close_pos + 3..];
                in_html_comment = has_unclosed_html_comment(after);
            }
            continue;
        }

        if let Some(fence) = detect_opening_fence(text) {
            ignored[idx] = true;
            active_fence = Some(fence);
            continue;
        }

        let trimmed = text.trim();
        if trimmed == BACKLOG_START_MARKER {
            ignored[idx] = true;
            start_markers.push(idx);
            continue;
        }
        if trimmed == BACKLOG_END_MARKER {
            ignored[idx] = true;
            end_markers.push(idx);
            continue;
        }

        if has_unclosed_html_comment(text) {
            in_html_comment = true;
            if trimmed.starts_with("<!--") {
                ignored[idx] = true;
            }
            continue;
        }

        if trimmed.starts_with("<!--") && trimmed.ends_with("-->") {
            ignored[idx] = true;
        }
    }

    (ignored, start_markers, end_markers)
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

fn resolve_active_slice(
    total_lines: usize,
    start_markers: &[usize],
    end_markers: &[usize],
) -> Result<(usize, usize, bool), BacklogSchemaError> {
    match (start_markers.len(), end_markers.len()) {
        (0, 0) => Ok((0, total_lines, false)),
        (1, 1) => {
            let start = start_markers[0];
            let end = end_markers[0];
            if start < end {
                Ok((start + 1, end, true))
            } else {
                Err(BacklogSchemaError::MismatchedBoundaryMarkers {
                    details: format!("{BACKLOG_END_MARKER} appears before {BACKLOG_START_MARKER}"),
                })
            }
        }
        (s, e) => Err(BacklogSchemaError::MismatchedBoundaryMarkers {
            details: format!(
                "expected 0 or 1 matched pair of boundary markers, found {s} start and {e} end marker(s)"
            ),
        }),
    }
}

fn parse_pipe_row(raw: &str, line: &LineSpan) -> Option<RawPipeRow> {
    parse_pipe_row_at(&raw[line.line_start..line.content_end], line.line_start)
}

pub(crate) fn pipe_row_cells(text: &str) -> Vec<&str> {
    let Some(row) = parse_pipe_row_at(text, 0) else {
        return Vec::new();
    };
    row.cells
        .iter()
        .map(|cell| text[cell.raw_start..cell.raw_end].trim())
        .collect()
}

fn parse_pipe_row_at(text: &str, line_start: usize) -> Option<RawPipeRow> {
    if text.trim().is_empty() {
        return None;
    }

    let bytes = text.as_bytes();
    let mut lead = 0;
    while lead < bytes.len() && matches!(bytes[lead], b' ' | b'\t') {
        lead += 1;
    }
    let mut trail = bytes.len();
    while trail > lead && matches!(bytes[trail - 1], b' ' | b'\t') {
        trail -= 1;
    }
    if lead >= trail {
        return None;
    }

    let trimmed = &bytes[lead..trail];
    let mut unescaped_pipe_positions = Vec::new();
    for (idx, &b) in trimmed.iter().enumerate() {
        if b == b'|' && !is_escaped_at(trimmed, idx) {
            unescaped_pipe_positions.push(idx);
        }
    }

    if unescaped_pipe_positions.is_empty() {
        return None;
    }

    let has_leading_pipe = unescaped_pipe_positions.first() == Some(&0);
    let has_trailing_pipe = unescaped_pipe_positions.len() > usize::from(has_leading_pipe)
        && unescaped_pipe_positions.last() == Some(&(trimmed.len() - 1));

    let inner_start = usize::from(has_leading_pipe);
    let inner_end = if has_trailing_pipe {
        trimmed.len() - 1
    } else {
        trimmed.len()
    };

    let mut cells = Vec::new();
    let mut cell_start = inner_start;
    for &pipe_pos in &unescaped_pipe_positions {
        if pipe_pos < inner_start || pipe_pos >= inner_end {
            continue;
        }
        cells.push(RawCellSpan {
            raw_start: line_start + lead + cell_start,
            raw_end: line_start + lead + pipe_pos,
        });
        cell_start = pipe_pos + 1;
    }
    cells.push(RawCellSpan {
        raw_start: line_start + lead + cell_start,
        raw_end: line_start + lead + inner_end,
    });

    Some(RawPipeRow {
        leading_ws_end: line_start + lead,
        trailing_ws_start: line_start + trail,
        has_leading_pipe,
        has_trailing_pipe,
        cells,
    })
}

fn is_escaped_at(bytes: &[u8], idx: usize) -> bool {
    let mut backslashes = 0usize;
    let mut i = idx;
    while i > 0 && bytes[i - 1] == b'\\' {
        backslashes += 1;
        i -= 1;
    }
    backslashes % 2 == 1
}

fn read_cell(raw: &str, span: RawCellSpan) -> String {
    let slice = raw[span.raw_start..span.raw_end].trim();
    unescape_gfm_pipes(slice)
}

/// Unescapes GFM backslash-escaped pipes (`\|` -> `|`) while preserving other content.
pub fn unescape_gfm_pipes(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' && chars.peek() == Some(&'|') {
            chars.next();
            out.push('|');
        } else {
            out.push(ch);
        }
    }
    out
}

/// Escapes literal pipe characters as `\|` for GFM table cells.
pub fn escape_gfm_pipes(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        if ch == '|' {
            out.push('\\');
            out.push('|');
        } else {
            out.push(ch);
        }
    }
    out
}

struct HeaderClassification {
    distinct_count: usize,
    present: HashSet<RequiredColumn>,
    duplicate_required: Option<RequiredColumn>,
    column_map: Option<BacklogColumnMap>,
}

fn classify_header(raw: &str, row: &RawPipeRow) -> HeaderClassification {
    let mut present = HashSet::new();
    let mut duplicate_required = None;
    let mut issue_number = None;
    let mut work_item = None;
    let mut subsystems = None;
    let mut owner = None;
    let mut outcome = None;
    let mut prerequisite = None;

    for (idx, span) in row.cells.iter().enumerate() {
        let name = read_cell(raw, *span).to_ascii_lowercase();
        let req = match name.as_str() {
            "#" => Some(RequiredColumn::IssueNumber),
            "work item" => Some(RequiredColumn::WorkItem),
            "subsystems" => Some(RequiredColumn::Subsystems),
            "owner" => Some(RequiredColumn::Owner),
            "outcome" => Some(RequiredColumn::Outcome),
            "prerequisite" | "prerequisites" => Some(RequiredColumn::Prerequisite),
            _ => None,
        };

        if let Some(col) = req {
            if !present.insert(col) {
                duplicate_required.get_or_insert(col);
            }
            match col {
                RequiredColumn::IssueNumber => issue_number.get_or_insert(idx),
                RequiredColumn::WorkItem => work_item.get_or_insert(idx),
                RequiredColumn::Subsystems => subsystems.get_or_insert(idx),
                RequiredColumn::Owner => owner.get_or_insert(idx),
                RequiredColumn::Outcome => outcome.get_or_insert(idx),
                RequiredColumn::Prerequisite => prerequisite.get_or_insert(idx),
            };
        }
    }

    let distinct_count = present.len();
    let column_map = if distinct_count == 6 && duplicate_required.is_none() {
        Some(BacklogColumnMap {
            column_count: row.cells.len(),
            issue_number: issue_number.expect("issue_number"),
            work_item: work_item.expect("work_item"),
            subsystems: subsystems.expect("subsystems"),
            owner: owner.expect("owner"),
            outcome: outcome.expect("outcome"),
            prerequisite: prerequisite.expect("prerequisite"),
        })
    } else {
        None
    };

    HeaderClassification {
        distinct_count,
        present,
        duplicate_required,
        column_map,
    }
}

fn is_valid_separator_row(raw: &str, row: &RawPipeRow, expected_cols: usize) -> bool {
    if row.cells.len() != expected_cols {
        return false;
    }
    row.cells.iter().all(|span| {
        let trimmed = raw[span.raw_start..span.raw_end].trim();
        is_valid_delimiter_cell(trimmed)
    })
}

fn is_valid_delimiter_cell(cell: &str) -> bool {
    let s = cell.strip_prefix(':').unwrap_or(cell);
    let s = s.strip_suffix(':').unwrap_or(s);
    !s.is_empty() && s.bytes().all(|b| b == b'-')
}

fn skip_table_data_rows(
    raw: &str,
    lines: &[LineSpan],
    ignored: &[bool],
    start: usize,
    active_end: usize,
) -> usize {
    let mut idx = start;
    while idx < active_end {
        if ignored[idx] {
            break;
        }
        if parse_pipe_row(raw, &lines[idx]).is_none() {
            break;
        }
        idx += 1;
    }
    idx
}

fn parse_positive_issue_number(raw: &str) -> Option<u64> {
    let bytes = raw.as_bytes();
    if bytes.is_empty() || bytes[0] == b'0' || !bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    raw.parse::<u64>().ok().filter(|&n| n >= 1)
}

fn parse_issue_number_cell(cell: &str) -> Option<u64> {
    let trimmed = cell.trim();
    let digits = trimmed.strip_prefix('#').unwrap_or(trimmed);
    parse_positive_issue_number(digits)
}

fn extract_leading_work_item_issue_number(work_item: &str) -> Option<u64> {
    let trimmed = work_item.trim_start();
    let rest = trimmed
        .strip_prefix('#')
        .or_else(|| trimmed.strip_prefix("[#"))?;
    let digit_len = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digit_len == 0 {
        return None;
    }
    // Avoid misinterpreting `#123abc` as an issue number prefix.
    if let Some(&next) = rest.as_bytes().get(digit_len)
        && next.is_ascii_alphanumeric()
    {
        return None;
    }
    parse_positive_issue_number(&rest[..digit_len])
}

/// Validates and normalizes an `Owner` cell (`""`, `` `@<login>` ``, `@<login>`, or `<login>`).
pub fn parse_owner_cell(raw: &str) -> Result<Option<String>, &'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }

    let unquoted = if trimmed.starts_with('`') && trimmed.ends_with('`') && trimmed.len() >= 2 {
        &trimmed[1..trimmed.len() - 1]
    } else {
        trimmed
    };

    let login = unquoted.strip_prefix('@').unwrap_or(unquoted);
    if !is_valid_github_login(login) {
        return Err("invalid_owner");
    }
    Ok(Some(login.to_string()))
}

/// Checks ADR 0004 GitHub login rules: `[A-Za-z0-9-]`, max 39 chars, optional `[bot]`.
pub fn is_valid_github_login(login: &str) -> bool {
    let base = login.strip_suffix("[bot]").unwrap_or(login);
    let bytes = base.as_bytes();
    if bytes.is_empty() || bytes.len() > 39 {
        return false;
    }
    if !bytes[0].is_ascii_alphanumeric() || !bytes[bytes.len() - 1].is_ascii_alphanumeric() {
        return false;
    }
    bytes
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || b == b'-')
}

fn parse_subsystems_cell(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") || trimmed == "-" {
        return Vec::new();
    }
    trimmed
        .split(',')
        .filter_map(|part| {
            let p = part.trim();
            let stripped = if p.starts_with('`') && p.ends_with('`') && p.len() >= 2 {
                p[1..p.len() - 1].trim()
            } else {
                p
            };
            if stripped.is_empty() {
                None
            } else {
                Some(stripped.to_string())
            }
        })
        .collect()
}

// ---------- Prerequisite parsing & cycle detection (ADR 0004 Section 3) ----------

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid prerequisite token '{token}': {reason}")]
pub struct PrerequisiteParseError {
    pub token: String,
    pub reason: String,
}

/// Parses a `Prerequisite` cell per ADR 0004 Section 3:
/// - Empty sentinels (`""`, `None`, `-`, `—`, `N/A`, case-insensitive) -> `Ok(vec![])`
/// - Multi-item separators (`,`, `;`, whitespace)
/// - Accepted tokens: `#<n>`, `<n>`, and same-repo Markdown issue links `[#<n>](url)` / `[<n>](url)`
/// - Cross-repo refs, PR links, zero/negative numbers, or arbitrary prose -> `Err`
/// - Deduplicates while preserving first-seen order.
pub fn parse_prerequisites(
    raw: &str,
    repo: Option<&str>,
) -> Result<Vec<u64>, PrerequisiteParseError> {
    let trimmed = raw.trim();
    if is_empty_prerequisite_sentinel(trimmed) {
        return Ok(Vec::new());
    }

    let tokens = tokenize_prerequisites(trimmed);
    if tokens.is_empty() {
        return Err(PrerequisiteParseError {
            token: trimmed.to_string(),
            reason: "separator-only prerequisite cell".to_string(),
        });
    }

    let mut seen = HashSet::new();
    let mut result = Vec::with_capacity(tokens.len());

    for token in tokens {
        let num = parse_single_prerequisite_token(&token, repo)?;
        if seen.insert(num) {
            result.push(num);
        }
    }

    Ok(result)
}

fn is_empty_prerequisite_sentinel(trimmed: &str) -> bool {
    trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("none")
        || trimmed == "-"
        || trimmed == "\u{2014}"
        || trimmed.eq_ignore_ascii_case("n/a")
}

fn tokenize_prerequisites(input: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let chars: Vec<(usize, char)> = input.char_indices().collect();
    let mut i = 0;

    while i < chars.len() {
        let (_, ch) = chars[i];
        if ch == ',' || ch == ';' || ch.is_whitespace() {
            i += 1;
            continue;
        }

        let start_byte = chars[i].0;
        if ch == '[' {
            // Keep Markdown link `[label](url)` intact even if label contains spaces.
            let mut j = i + 1;
            let mut found_link_end = None;
            while j < chars.len() {
                if chars[j].1 == ']' && j + 1 < chars.len() && chars[j + 1].1 == '(' {
                    let mut k = j + 2;
                    while k < chars.len() {
                        if chars[k].1 == ')' {
                            found_link_end = Some(k + 1);
                            break;
                        }
                        k += 1;
                    }
                    break;
                }
                j += 1;
            }
            if let Some(end_idx) = found_link_end {
                let end_byte = if end_idx < chars.len() {
                    chars[end_idx].0
                } else {
                    input.len()
                };
                tokens.push(input[start_byte..end_byte].to_string());
                i = end_idx;
                continue;
            }
        }

        let mut j = i;
        while j < chars.len() {
            let c = chars[j].1;
            if c == ',' || c == ';' || c.is_whitespace() {
                break;
            }
            j += 1;
        }
        let end_byte = if j < chars.len() {
            chars[j].0
        } else {
            input.len()
        };
        tokens.push(input[start_byte..end_byte].to_string());
        i = j;
    }

    tokens
}

fn parse_single_prerequisite_token(
    token: &str,
    repo: Option<&str>,
) -> Result<u64, PrerequisiteParseError> {
    if let Some(stripped) = token.strip_prefix('[')
        && let Some((label, rest)) = stripped.split_once("](")
        && let Some(url_str) = rest.strip_suffix(')')
    {
        let label_trimmed = label.trim();
        let label_digits = label_trimmed.strip_prefix('#').unwrap_or(label_trimmed);
        let label_num =
            parse_positive_issue_number(label_digits).ok_or_else(|| PrerequisiteParseError {
                token: token.to_string(),
                reason: "markdown link label must be #<n> or <n>".to_string(),
            })?;

        let url_num = parse_same_repo_issue_url(url_str.trim(), repo).ok_or_else(|| {
            PrerequisiteParseError {
                token: token.to_string(),
                reason: "markdown link target is not a valid same-repository issue URL".to_string(),
            }
        })?;

        if label_num != url_num {
            return Err(PrerequisiteParseError {
                token: token.to_string(),
                reason: format!(
                    "markdown link label #{label_num} does not match target issue #{url_num}"
                ),
            });
        }
        return Ok(label_num);
    }

    if let Some(digits) = token.strip_prefix('#') {
        return parse_positive_issue_number(digits).ok_or_else(|| PrerequisiteParseError {
            token: token.to_string(),
            reason: "expected positive issue number after '#'".to_string(),
        });
    }

    parse_positive_issue_number(token).ok_or_else(|| PrerequisiteParseError {
        token: token.to_string(),
        reason: "expected #<n>, <n>, or same-repo issue link".to_string(),
    })
}

fn parse_same_repo_issue_url(raw_url: &str, expected_repo: Option<&str>) -> Option<u64> {
    let without_fragment = raw_url.split('#').next().unwrap_or(raw_url);
    let clean = without_fragment
        .split('?')
        .next()
        .unwrap_or(without_fragment)
        .trim_end_matches('/');

    if clean.starts_with("https://") || clean.starts_with("http://") {
        let parsed = Url::parse(clean).ok()?;
        let segments: Vec<&str> = parsed.path_segments()?.collect();
        if segments.len() != 4 || segments[2] != "issues" {
            return None;
        }
        let link_repo = format!("{}/{}", segments[0], segments[1]);
        if let Some(expected) = expected_repo
            && !link_repo.eq_ignore_ascii_case(expected.trim())
        {
            return None;
        }
        return parse_positive_issue_number(segments[3]);
    }

    if let Some(root_rel) = clean.strip_prefix('/') {
        let segments: Vec<&str> = root_rel.split('/').collect();
        match segments.as_slice() {
            ["issues", num] => return parse_positive_issue_number(num),
            [owner, name, "issues", num] => {
                let link_repo = format!("{owner}/{name}");
                if let Some(expected) = expected_repo
                    && !link_repo.eq_ignore_ascii_case(expected.trim())
                {
                    return None;
                }
                return parse_positive_issue_number(num);
            }
            _ => return None,
        }
    }

    let mut rel = clean;
    while let Some(stripped) = rel.strip_prefix("./").or_else(|| rel.strip_prefix("../")) {
        rel = stripped;
    }
    let rest = rel.strip_prefix("issues/")?;
    parse_positive_issue_number(rest)
}

/// Prerequisite anomaly reason codes matching ADR 0004 Section 3 & Section 6 and ADR 0019 Section 3.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrerequisiteAnomalyReason {
    CyclicPrerequisite,
    ClosedNotPlanned,
    ClosedDuplicate,
    MissingIssue,
    NotAnIssue,
    InaccessibleCrossRepoBlocker,
}

impl PrerequisiteAnomalyReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CyclicPrerequisite => "cyclic_prerequisite",
            Self::ClosedNotPlanned => "closed_not_planned",
            Self::ClosedDuplicate => "closed_duplicate",
            Self::MissingIssue => "missing_issue",
            Self::NotAnIssue => "not_an_issue",
            Self::InaccessibleCrossRepoBlocker => "inaccessible_cross_repo_blocker",
        }
    }
}

/// Cycle anomaly discovered by three-color DFS across backlog rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CycleAnomaly {
    pub issue_number: u64,
    pub prerequisite_ref: String,
    pub cycle_path: Vec<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum DfsColor {
    White,
    Gray(usize),
    Clean,
    Cyclic {
        trigger_prereq: u64,
        cycle_path: Vec<u64>,
    },
}

/// Runs three-color DFS cycle detection over merged same-repo `(table_edges, native_edges)`
/// (ADR 0004 Section 3, ADR 0019 Section 3 & Section 6).
///
/// Returns an anomaly entry for every issue participating in a pure table, pure native, or
/// hybrid table+native cycle OR transitively depending on one.
pub fn detect_prerequisite_cycles(
    table_edges: &BTreeMap<u64, Vec<u64>>,
    native_edges: &BTreeMap<u64, Vec<u64>>,
) -> BTreeMap<u64, CycleAnomaly> {
    let mut adj: BTreeMap<u64, Vec<u64>> = BTreeMap::new();
    for (&node, edges) in table_edges {
        let entry = adj.entry(node).or_default();
        for &target in edges {
            if !entry.contains(&target) {
                entry.push(target);
            }
        }
    }
    for (&node, edges) in native_edges {
        let entry = adj.entry(node).or_default();
        for &target in edges {
            if !entry.contains(&target) {
                entry.push(target);
            }
        }
    }

    let order: Vec<u64> = adj.keys().copied().collect();
    let mut state: HashMap<u64, DfsColor> = order.iter().map(|&n| (n, DfsColor::White)).collect();
    let mut stack: Vec<u64> = Vec::new();

    for &node in &order {
        if matches!(state.get(&node), Some(DfsColor::White)) {
            dfs_visit(node, &adj, &mut state, &mut stack);
        }
    }

    let mut anomalies = BTreeMap::new();
    for &node in &order {
        if let Some(DfsColor::Cyclic {
            trigger_prereq,
            cycle_path,
        }) = state.get(&node)
        {
            anomalies.insert(
                node,
                CycleAnomaly {
                    issue_number: node,
                    prerequisite_ref: format!("#{trigger_prereq}"),
                    cycle_path: cycle_path.clone(),
                },
            );
        }
    }

    anomalies
}

fn dfs_visit(
    u: u64,
    adj: &BTreeMap<u64, Vec<u64>>,
    state: &mut HashMap<u64, DfsColor>,
    stack: &mut Vec<u64>,
) -> Option<(u64, Vec<u64>)> {
    let stack_idx = stack.len();
    stack.push(u);
    state.insert(u, DfsColor::Gray(stack_idx));

    let neighbors = adj.get(&u).cloned().unwrap_or_default();
    let mut cyclic_result: Option<(u64, Vec<u64>)> = None;

    for v in neighbors {
        if !adj.contains_key(&v) {
            continue;
        }
        match state.get(&v).cloned() {
            Some(DfsColor::Gray(v_idx)) => {
                let mut cycle_path = stack[v_idx..].to_vec();
                cycle_path.push(v);
                cyclic_result.get_or_insert((v, cycle_path));
            }
            Some(DfsColor::White) => {
                if let Some((_, child_cycle)) = dfs_visit(v, adj, state, stack) {
                    cyclic_result.get_or_insert((v, child_cycle));
                }
            }
            Some(DfsColor::Cyclic { cycle_path, .. }) => {
                cyclic_result.get_or_insert((v, cycle_path));
            }
            Some(DfsColor::Clean) | None => {}
        }
    }

    stack.pop();

    if let Some((trigger_prereq, cycle_path)) = cyclic_result {
        state.insert(
            u,
            DfsColor::Cyclic {
                trigger_prereq,
                cycle_path: cycle_path.clone(),
            },
        );
        Some((trigger_prereq, cycle_path))
    } else {
        state.insert(u, DfsColor::Clean);
        None
    }
}

/// Normalized live GitHub state of a referenced prerequisite issue (ADR 0004 Section 3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveIssueState {
    Open,
    Closed {
        state_reason: Option<IssueStateReason>,
    },
    Missing,
    PullRequest,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IssueStateReason {
    Completed,
    NotPlanned,
    Duplicate,
    Other,
}

impl IssueStateReason {
    pub fn from_github_str(raw: Option<&str>) -> Option<Self> {
        let s = raw?.trim();
        if s.is_empty() {
            return None;
        }
        if s.eq_ignore_ascii_case("completed") {
            Some(Self::Completed)
        } else if s.eq_ignore_ascii_case("not_planned") {
            Some(Self::NotPlanned)
        } else if s.eq_ignore_ascii_case("duplicate") {
            Some(Self::Duplicate)
        } else {
            Some(Self::Other)
        }
    }
}

/// Evaluation outcome of a single prerequisite against live GitHub state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrerequisiteStateEvaluation {
    Satisfied,
    BlockedOpen,
    BlockedAnomaly(PrerequisiteAnomalyReason),
}

/// Maps live GitHub issue state to ADR 0004 Section 3 prerequisite satisfaction rules.
pub fn evaluate_live_prerequisite_state(state: &LiveIssueState) -> PrerequisiteStateEvaluation {
    match state {
        LiveIssueState::Closed {
            state_reason: None | Some(IssueStateReason::Completed),
        } => PrerequisiteStateEvaluation::Satisfied,
        LiveIssueState::Open => PrerequisiteStateEvaluation::BlockedOpen,
        LiveIssueState::Closed {
            state_reason: Some(IssueStateReason::NotPlanned | IssueStateReason::Other),
        } => {
            PrerequisiteStateEvaluation::BlockedAnomaly(PrerequisiteAnomalyReason::ClosedNotPlanned)
        }
        LiveIssueState::Closed {
            state_reason: Some(IssueStateReason::Duplicate),
        } => {
            PrerequisiteStateEvaluation::BlockedAnomaly(PrerequisiteAnomalyReason::ClosedDuplicate)
        }
        LiveIssueState::Missing => {
            PrerequisiteStateEvaluation::BlockedAnomaly(PrerequisiteAnomalyReason::MissingIssue)
        }
        LiveIssueState::PullRequest => {
            PrerequisiteStateEvaluation::BlockedAnomaly(PrerequisiteAnomalyReason::NotAnIssue)
        }
    }
}

// ---------- Surgical row patcher & pre-write invariant self-check (ADR 0004 Section 2) ----------

/// New rows are always unowned. The writer supplies the issue prefix and Markdown padding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewBacklogRow {
    pub issue_number: u64,
    pub title: String,
    pub subsystems: Vec<String>,
    pub outcome: String,
    pub prerequisites: Vec<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InsertPosition {
    Before(u64),
    After(u64),
    EndOfTable,
}

impl InsertPosition {
    fn index(self, doc: &BacklogDocument) -> Result<usize, BacklogPatchError> {
        match self {
            Self::Before(n) => Ok(require_valid_target_row(doc, n)?.0),
            Self::After(n) => Ok(require_valid_target_row(doc, n)?.0 + 1),
            Self::EndOfTable => Ok(doc.rows.len()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParentDisposition {
    ReplaceWithChildren,
    /// Retain the parent at its priority and insert its children immediately after it.
    RescopeParent {
        outcome: String,
        /// Inserted child issue numbers to append to the parent's existing prerequisites,
        /// in first-seen order. An empty list adds no dependencies.
        child_prerequisites: Vec<u64>,
    },
}

/// Lifecycle mutation to apply surgically to the central Backlog Issue body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BacklogMutation {
    /// Stage 1 Tier 3 claim: set `Owner` to `` `@<agent>` `` and `Outcome` to `In progress`.
    Claim { issue_number: u64, agent: String },
    /// Stage 3 PR opened (or other in-progress outcome update): keep `Owner` unchanged, update `Outcome`.
    UpdateOutcome {
        issue_number: u64,
        agent: String,
        outcome: String,
    },
    /// Stages 2 / 3–5 / 6 handoff release: clear `Owner` and set `Outcome`.
    Release {
        issue_number: u64,
        agent: String,
        outcome: String,
    },
    /// Stage 6 completion: idempotently remove row `#<n>` and strip `#<n>` from remaining valid rows' `Prerequisite` cells.
    Complete { issue_number: u64 },
    /// Stage 1 best-effort closed-row reconciliation: idempotently remove row `#<n>` and strip
    /// `#<n>` from remaining valid rows' `Prerequisite` cells without posting Stage 6 diagnostic
    /// issue comments or sleeping for Stage 6 recovery on lock/verification failure.
    ReconcileComplete { issue_number: u64 },
    /// Compare-and-set only the outcome of an unowned Stage 6 handoff.
    ReconcileHandoff {
        issue_number: u64,
        pr_number: u64,
        stale: bool,
    },
    InsertRow {
        position: InsertPosition,
        row: NewBacklogRow,
    },
    ReplaceRow {
        issue_number: u64,
        agent: String,
        children: Vec<NewBacklogRow>,
    },
    /// Replace `old` in the specified rows (`None` selects all valid dependents).
    /// An empty `new` list removes the reference.
    UpdatePrerequisites {
        old: u64,
        new: Vec<u64>,
        targets: Option<BTreeSet<u64>>,
    },
    /// `downstream` maps each dependent to the ordered refs replacing the parent.
    /// A rescope may keep the parent in a dependent's list, but the parent is never a
    /// downstream target. Use `RescopeParent::child_prerequisites` for its blockers.
    Decompose {
        issue_number: u64,
        agent: String,
        children: Vec<NewBacklogRow>,
        disposition: ParentDisposition,
        downstream: BTreeMap<u64, Vec<u64>>,
    },
}

impl BacklogMutation {
    pub fn claim(issue_number: u64, agent: impl Into<String>) -> Self {
        Self::Claim {
            issue_number,
            agent: agent.into(),
        }
    }

    pub fn release_needs_clarification(issue_number: u64, agent: impl Into<String>) -> Self {
        Self::Release {
            issue_number,
            agent: agent.into(),
            outcome: OUTCOME_NEEDS_CLARIFICATION.to_string(),
        }
    }

    pub fn release_already_resolved(issue_number: u64, agent: impl Into<String>) -> Self {
        Self::Release {
            issue_number,
            agent: agent.into(),
            outcome: OUTCOME_ALREADY_RESOLVED.to_string(),
        }
    }

    pub fn release_too_complex(issue_number: u64, agent: impl Into<String>) -> Self {
        Self::Release {
            issue_number,
            agent: agent.into(),
            outcome: OUTCOME_TOO_COMPLEX.to_string(),
        }
    }

    pub fn pr_opened(issue_number: u64, agent: impl Into<String>, pr_number: u64) -> Self {
        Self::UpdateOutcome {
            issue_number,
            agent: agent.into(),
            outcome: outcome_pr_awaiting_checks_review(pr_number),
        }
    }

    pub fn escalate_needs_human(issue_number: u64, agent: impl Into<String>) -> Self {
        Self::Release {
            issue_number,
            agent: agent.into(),
            outcome: OUTCOME_NEEDS_HUMAN.to_string(),
        }
    }

    pub fn handoff_human_merge(
        issue_number: u64,
        agent: impl Into<String>,
        pr_number: u64,
    ) -> Self {
        Self::Release {
            issue_number,
            agent: agent.into(),
            outcome: outcome_ready_for_human_merge(pr_number),
        }
    }

    pub const fn complete(issue_number: u64) -> Self {
        Self::Complete { issue_number }
    }

    pub const fn reconcile_complete(issue_number: u64) -> Self {
        Self::ReconcileComplete { issue_number }
    }

    pub const fn issue_number(&self) -> u64 {
        match self {
            Self::Claim { issue_number, .. }
            | Self::UpdateOutcome { issue_number, .. }
            | Self::Release { issue_number, .. }
            | Self::Complete { issue_number }
            | Self::ReconcileComplete { issue_number }
            | Self::ReconcileHandoff { issue_number, .. }
            | Self::ReplaceRow { issue_number, .. }
            | Self::Decompose { issue_number, .. } => *issue_number,
            Self::InsertRow { row, .. } => row.issue_number,
            Self::UpdatePrerequisites { old, .. } => *old,
        }
    }

    pub const fn lock_purpose(&self) -> LockPurpose {
        match self {
            Self::Claim { .. } => LockPurpose::Claim,
            Self::UpdateOutcome { .. } | Self::ReconcileHandoff { .. } => LockPurpose::Outcome,
            Self::Release { .. } => LockPurpose::Release,
            Self::Complete { .. } | Self::ReconcileComplete { .. } => LockPurpose::Complete,
            Self::InsertRow { .. } | Self::ReplaceRow { .. } | Self::UpdatePrerequisites { .. } => {
                LockPurpose::Groom
            }
            Self::Decompose { .. } => LockPurpose::Decompose,
        }
    }

    pub const fn action_name(&self) -> &'static str {
        match self {
            Self::InsertRow { .. } => "insert_row",
            Self::ReplaceRow { .. } => "replace_row",
            Self::UpdatePrerequisites { .. } => "update_prerequisites",
            _ => self.lock_purpose().as_str(),
        }
    }

    fn inserted_rows(&self) -> &[NewBacklogRow] {
        match self {
            Self::InsertRow { row, .. } => std::slice::from_ref(row),
            Self::ReplaceRow { children, .. } | Self::Decompose { children, .. } => children,
            _ => &[],
        }
    }

    /// Expected logical (unescaped) `Outcome` value written by this mutation, if applicable.
    pub fn expected_outcome_logical(&self) -> Option<String> {
        match self {
            Self::Claim { .. } => Some(OUTCOME_IN_PROGRESS.to_string()),
            Self::ReconcileHandoff {
                pr_number, stale, ..
            } => Some(if *stale {
                outcome_stale_handoff(*pr_number)
            } else {
                outcome_ready_for_human_merge(*pr_number)
            }),
            Self::UpdateOutcome { outcome, .. }
            | Self::Release { outcome, .. }
            | Self::Decompose {
                disposition: ParentDisposition::RescopeParent { outcome, .. },
                ..
            } => Some(unescape_gfm_pipes(&sanitize_agent_outcome(outcome))),
            _ => None,
        }
    }
}

/// Optional repo-wide CONWIP limit enforced during `BacklogMutation::Claim` on an unowned row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClaimConwipLimit {
    /// Maximum allowed repo-wide active backlog items (`limits.max_active_backlog_items`).
    pub max_active_backlog_items: usize,
    /// Open `issue/<n>-...` PRs whose linked issue is not owned in the backlog table
    /// (the same extra term `count_conwip_active_items` uses).
    pub extra_pr_only_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BacklogPatchError {
    #[error("unowned human merge handoff for issue #{issue_number} changed")]
    HandoffChanged { issue_number: u64 },
    #[error("backlog schema error: {0}")]
    SchemaError(#[from] BacklogSchemaError),

    #[error("target issue #{issue_number} not found in backlog table")]
    RowNotFound { issue_number: u64 },

    #[error("target row for issue #{issue_number} is malformed ({})", reason.reason_code())]
    MalformedTargetRow {
        issue_number: u64,
        row_index: usize,
        raw_issue: String,
        reason: RowMalformedReason,
    },

    #[error("target issue #{issue_number} is already claimed by '{current_owner}'")]
    AlreadyClaimed {
        issue_number: u64,
        current_owner: String,
    },

    #[error("repo-wide CONWIP cap reached ({active} active >= {max} max)")]
    ConwipCapReached { active: usize, max: usize },

    #[error(
        "target issue #{issue_number} is not owned by '{agent}' (current owner: {current_owner:?})"
    )]
    NotOwnedByAgent {
        issue_number: u64,
        agent: String,
        current_owner: Option<String>,
    },

    #[error("invalid agent login '{agent}' for backlog owner cell")]
    InvalidAgentLogin { agent: String },

    #[error("pre-write invariant self-check failed: {0}")]
    InvariantViolation(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatchedBacklog {
    pub body: String,
    pub changed: bool,
    pub removed_target_row: bool,
    pub updated_dependent_issues: Vec<u64>,
    /// Exact post-rewrite sets computed from the pre-write snapshot, not the verification GET.
    pub expected_prerequisites: BTreeMap<u64, Vec<u64>>,
    rescope_precondition: Option<RescopePrecondition>,
    pub unblocked_dependent_issues: Vec<u64>,
    /// Previously unblocked rows whose `Outcome` was reverted to `Blocked on prerequisites`
    /// (with empty prerequisites and empty `Owner`) and re-applied during a conflict retry.
    pub reapplied_unblocked_issues: Vec<u64>,
    /// Malformed non-target rows preserved verbatim (caller may log `backlog.row_malformed`).
    pub preserved_malformed_rows: Vec<(usize, String, RowMalformedReason)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RescopePrecondition {
    owner: Option<String>,
    outcome: String,
    prerequisites: BTreeSet<u64>,
}

/// Normalizes an agent-written `Outcome` cell per ADR 0004 Sections 1–2:
/// collapses CR/LF newlines to spaces, escapes `|` as `\|`, and caps at 200 characters
/// without leaving a dangling trailing escape backslash.
pub fn sanitize_agent_outcome(raw: &str) -> String {
    let mut collapsed = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            collapsed.push(' ');
        } else if ch == '\n' {
            collapsed.push(' ');
        } else {
            collapsed.push(ch);
        }
    }
    let trimmed = collapsed.trim();
    let escaped = escape_gfm_pipes(trimmed);
    truncate_gfm_cell_chars(&escaped, MAX_AGENT_OUTCOME_CHARS)
}

fn truncate_gfm_cell_chars(s: &str, max_chars: usize) -> String {
    let mut result = String::with_capacity(s.len().min(max_chars));
    let mut count = 0usize;
    let mut chars = s.chars().peekable();

    while let Some(ch) = chars.next() {
        if ch == '\\' && chars.peek() == Some(&'|') {
            if count + 2 > max_chars {
                break;
            }
            result.push('\\');
            result.push('|');
            chars.next();
            count += 2;
        } else {
            if count + 1 > max_chars {
                break;
            }
            result.push(ch);
            count += 1;
        }
    }

    result.trim_end().to_string()
}

/// Formats a normalized agent login into canonical `` `@<login>` `` `Owner` cell text.
pub fn format_agent_owner_cell(agent: &str) -> Result<String, BacklogPatchError> {
    let normalized = agent
        .trim()
        .trim_matches('`')
        .trim_start_matches('@')
        .to_string();
    if !is_valid_github_login(&normalized) {
        return Err(BacklogPatchError::InvalidAgentLogin {
            agent: agent.to_string(),
        });
    }
    Ok(format!("`@{normalized}`"))
}

fn format_padded_cell(value: &str) -> String {
    if value.is_empty() {
        " ".to_string()
    } else {
        format!(" {value} ")
    }
}

fn format_prerequisites(numbers: &[u64]) -> String {
    if numbers.is_empty() {
        return "None".to_string();
    }
    let mut seen = HashSet::new();
    numbers
        .iter()
        .filter(|&&n| seen.insert(n))
        .map(|n| format!("#{n}"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn format_new_rows(
    doc: &BacklogDocument,
    rows: &[NewBacklogRow],
) -> Result<String, BacklogPatchError> {
    if rows.is_empty() {
        return Err(BacklogPatchError::InvariantViolation(
            "replacement requires at least one child".into(),
        ));
    }
    let columns = doc.columns;
    let mut lines = Vec::with_capacity(rows.len());
    let mut seen = HashSet::new();
    for row in rows {
        let number = row.issue_number;
        if !seen.insert(number) || doc.find_row_by_issue(number).is_some() {
            return Err(BacklogPatchError::InvariantViolation(format!(
                "duplicate issue #{number}"
            )));
        }
        if row.title.contains(['\r', '\n'])
            || row.subsystems.iter().any(|tag| tag.contains(['\r', '\n']))
        {
            return Err(BacklogPatchError::InvariantViolation(format!(
                "multiline title or subsystem for #{number}"
            )));
        }
        let mut cells = vec![String::new(); columns.column_count];
        cells[columns.issue_number] = number.to_string();
        cells[columns.work_item] = format!("#{number} {}", escape_gfm_pipes(row.title.trim()));
        cells[columns.subsystems] = row
            .subsystems
            .iter()
            .map(|tag| format!("`{}`", escape_gfm_pipes(tag.trim())))
            .collect::<Vec<_>>()
            .join(", ");
        cells[columns.outcome] = sanitize_agent_outcome(&row.outcome);
        cells[columns.prerequisite] = format_prerequisites(&row.prerequisites);
        let mut line = String::from("|");
        for cell in cells {
            line.push_str(&format_padded_cell(&cell));
            line.push('|');
        }
        lines.push(line);
    }
    Ok(lines.join(doc.line_ending.as_str()))
}

fn insert_rows(
    body: &str,
    doc: &BacklogDocument,
    position: InsertPosition,
    lines: &str,
) -> Result<(usize, usize, String), BacklogPatchError> {
    let offset = doc
        .rows
        .get(position.index(doc)?)
        .map_or(doc.table_end, |row| row.raw.line_start);
    let newline = doc.line_ending.as_str();
    let text = if body[..offset].ends_with('\n') {
        format!("{lines}{newline}")
    } else {
        // The last row (or separator of an empty table) has no final newline.
        format!("{newline}{lines}")
    };
    Ok((offset, offset, text))
}

fn prerequisite_rewrites(
    doc: &BacklogDocument,
    mutation: &BacklogMutation,
) -> Result<BTreeMap<u64, Vec<u64>>, BacklogPatchError> {
    let old = mutation.issue_number();
    let mut expected = BTreeMap::new();
    match mutation {
        BacklogMutation::UpdatePrerequisites {
            targets: Some(targets),
            ..
        } => {
            for &target in targets {
                require_valid_target_row(doc, target)?;
            }
        }
        BacklogMutation::Decompose {
            downstream,
            children,
            disposition,
            ..
        } => {
            for (&target, refs) in downstream {
                require_valid_target_row(doc, target)?;
                if target == old
                    || refs.is_empty()
                    || refs.iter().any(|&n| {
                        !(children.iter().any(|c| c.issue_number == n)
                            || (n == old
                                && matches!(disposition, ParentDisposition::RescopeParent { .. })))
                    })
                {
                    return Err(BacklogPatchError::InvariantViolation(format!(
                        "invalid downstream rewrite for #{target}"
                    )));
                }
            }
        }
        BacklogMutation::UpdatePrerequisites { targets: None, .. } => {}
        _ => return Ok(expected),
    }
    for (_, row) in doc.valid_rows() {
        let target = row.issue_number;
        let new = match mutation {
            BacklogMutation::UpdatePrerequisites { targets, new, .. } => {
                if targets.as_ref().is_some_and(|set| !set.contains(&target))
                    || (targets.is_none() && !row.prerequisites.contains(&old))
                {
                    continue;
                }
                new
            }
            BacklogMutation::Decompose {
                disposition:
                    ParentDisposition::RescopeParent {
                        child_prerequisites,
                        ..
                    },
                children,
                ..
            } if target == old => {
                let mut refs = row.prerequisites.clone();
                for &number in child_prerequisites {
                    if !children.iter().any(|child| child.issue_number == number) {
                        return Err(BacklogPatchError::InvariantViolation(format!(
                            "prerequisite #{number} is not a child of rescoped parent #{old}"
                        )));
                    }
                    if !refs.contains(&number) {
                        refs.push(number);
                    }
                }
                expected.insert(target, refs);
                continue;
            }
            BacklogMutation::Decompose { downstream, .. } => {
                match (row.prerequisites.contains(&old), downstream.get(&target)) {
                    (true, Some(new)) => new,
                    (false, None) => continue,
                    _ => {
                        return Err(BacklogPatchError::InvariantViolation(format!(
                            "downstream plan does not match #{target}"
                        )));
                    }
                }
            }
            _ => unreachable!(),
        };
        let mut seen = HashSet::new();
        let refs = row
            .prerequisites
            .iter()
            .flat_map(|n| {
                if *n == old {
                    new.as_slice()
                } else {
                    std::slice::from_ref(n)
                }
            })
            .copied()
            .filter(|n| seen.insert(*n))
            .collect();
        expected.insert(target, refs);
    }
    Ok(expected)
}

fn rewrite_row_with_cell_edits(raw: &str, row: &RawRowSpan, edits: &[(usize, String)]) -> String {
    let mut out = String::with_capacity(row.content_end - row.line_start + 32);
    out.push_str(&raw[row.line_start..row.leading_ws_end]);
    out.push('|');
    for (col_idx, cell_span) in row.cells.iter().enumerate() {
        if col_idx > 0 {
            out.push('|');
        }
        if let Some((_, replacement)) = edits.iter().find(|(idx, _)| *idx == col_idx) {
            out.push_str(&format_padded_cell(replacement));
        } else {
            out.push_str(&raw[cell_span.raw_start..cell_span.raw_end]);
        }
    }
    out.push('|');
    out.push_str(&raw[row.trailing_ws_start..row.content_end]);
    out
}

/// Pure, I/O-free claim precondition evaluated against a freshly parsed [`BacklogDocument`]
/// (ADR 0004).
///
/// - Rejects with [`BacklogPatchError::AlreadyClaimed`] when the target row's `Owner` is set to
///   a different actor (compared case-insensitively after [`normalize_login_for_compare`]).
/// - Allows same-actor claims to proceed as an idempotent no-op.
/// - Rejects unowned rows with [`BacklogPatchError::ConwipCapReached`] when
///   `doc.count_active_backlog_items() + conwip_limit.extra_pr_only_count >= conwip_limit.max_active_backlog_items`.
/// - Never inspects `Outcome` prose.
pub fn check_claim_precondition(
    doc: &BacklogDocument,
    issue_number: u64,
    agent: &str,
    conwip_limit: Option<ClaimConwipLimit>,
) -> Result<(), BacklogPatchError> {
    let (_, row) = require_valid_target_row(doc, issue_number)?;
    let valid = row
        .as_valid()
        .expect("require_valid_target_row guarantees a valid row");
    let expected_agent = normalize_login_for_compare(agent);

    if let Some(current_owner) = valid.owner.as_deref() {
        if current_owner.eq_ignore_ascii_case(&expected_agent) {
            return Ok(());
        }
        return Err(BacklogPatchError::AlreadyClaimed {
            issue_number,
            current_owner: current_owner.to_string(),
        });
    }

    if let Some(limit) = conwip_limit {
        let active = doc
            .count_active_backlog_items()
            .saturating_add(limit.extra_pr_only_count);
        if active >= limit.max_active_backlog_items {
            return Err(BacklogPatchError::ConwipCapReached {
                active,
                max: limit.max_active_backlog_items,
            });
        }
    }

    Ok(())
}

fn check_owner_fencing(
    valid: &ValidBacklogRow,
    issue_number: u64,
    agent: &str,
) -> Result<(), BacklogPatchError> {
    let expected_agent = normalize_login_for_compare(agent);
    if valid
        .owner
        .as_deref()
        .is_some_and(|o| o.eq_ignore_ascii_case(&expected_agent))
    {
        Ok(())
    } else {
        Err(BacklogPatchError::NotOwnedByAgent {
            issue_number,
            agent: expected_agent,
            current_owner: valid.owner.clone(),
        })
    }
}

/// Dependency-source controls for `BacklogMutation::Complete` / `ReconcileComplete`
/// surgical patching and semantic verification (ADR 0019 Section 3).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CompletePatchOptions {
    /// Active `backlog.dependency_source` mode (`Merged`, `Table`, or `Native`).
    pub dependency_source: DependencySource,
    /// Dependent issue numbers known (from pre-lock native `blockedBy` hydration in `Merged`
    /// mode) to still have at least one unsatisfied native blocker other than the completed
    /// issue. When `dependency_source == DependencySource::Merged`, these rows still have
    /// `#<completed>` stripped from their Markdown `Prerequisite` cell, while their `Outcome`
    /// stays `Blocked on prerequisites` instead of transitioning to `Ready for implementation`.
    pub native_still_blocked_issues: BTreeSet<u64>,
}

/// Applies a surgical row patch to `raw_body` and runs the ADR 0004 Section 2 pre-write
/// invariant self-check before returning.
pub fn patch_backlog_body(
    raw_body: &str,
    repo: Option<&str>,
    mutation: &BacklogMutation,
) -> Result<PatchedBacklog, BacklogPatchError> {
    patch_backlog_body_with_conwip(raw_body, repo, mutation, None)
}

/// Applies a surgical row patch to `raw_body` with an optional repo-wide CONWIP limit for
/// `BacklogMutation::Claim`.
pub fn patch_backlog_body_with_conwip(
    raw_body: &str,
    repo: Option<&str>,
    mutation: &BacklogMutation,
    conwip_limit: Option<ClaimConwipLimit>,
) -> Result<PatchedBacklog, BacklogPatchError> {
    patch_backlog_body_for_retry_with_conwip(raw_body, repo, mutation, &[], conwip_limit)
}

/// Applies a surgical row patch to `raw_body` during a post-write conflict retry, carrying
/// forward any dependent issue numbers previously unblocked by an earlier attempt of
/// `BacklogMutation::Complete` so a partial revert of an unblocked row's `Outcome` is re-applied.
///
/// `previously_unblocked` only affects `BacklogMutation::Complete` and is ignored for all other
/// mutation variants.
pub fn patch_backlog_body_for_retry(
    raw_body: &str,
    repo: Option<&str>,
    mutation: &BacklogMutation,
    previously_unblocked: &[u64],
) -> Result<PatchedBacklog, BacklogPatchError> {
    patch_backlog_body_for_retry_with_conwip(raw_body, repo, mutation, previously_unblocked, None)
}

/// Applies a surgical row patch to `raw_body` during a post-write conflict retry with an optional
/// repo-wide CONWIP limit for `BacklogMutation::Claim`.
pub fn patch_backlog_body_for_retry_with_conwip(
    raw_body: &str,
    repo: Option<&str>,
    mutation: &BacklogMutation,
    previously_unblocked: &[u64],
    conwip_limit: Option<ClaimConwipLimit>,
) -> Result<PatchedBacklog, BacklogPatchError> {
    let default_options = CompletePatchOptions {
        dependency_source: DependencySource::Table,
        native_still_blocked_issues: BTreeSet::new(),
    };
    patch_backlog_body_with_complete_options(
        raw_body,
        repo,
        mutation,
        previously_unblocked,
        conwip_limit,
        &default_options,
    )
}

/// Applies a surgical row patch to `raw_body` with ADR 0019 dependency-source options for
/// `BacklogMutation::Complete` / `ReconcileComplete` and optional repo-wide CONWIP limit for
/// `BacklogMutation::Claim`.
pub fn patch_backlog_body_with_complete_options(
    raw_body: &str,
    repo: Option<&str>,
    mutation: &BacklogMutation,
    previously_unblocked: &[u64],
    conwip_limit: Option<ClaimConwipLimit>,
    complete_options: &CompletePatchOptions,
) -> Result<PatchedBacklog, BacklogPatchError> {
    let doc = parse_backlog_document(raw_body, repo)?;

    let mut replacements: Vec<(usize, usize, String)> = Vec::new();
    let mut removed_target_row = false;
    let mut updated_dependent_issues = Vec::new();
    let mut unblocked_dependent_issues = Vec::new();
    let mut reapplied_unblocked_issues = Vec::new();
    let mut expected_modified_indices: BTreeSet<usize> = BTreeSet::new();
    let mut removed_row_index: Option<usize> = None;
    let mut rescope_precondition = None;

    match mutation {
        BacklogMutation::InsertRow { row, position } => {
            let line = format_new_rows(&doc, std::slice::from_ref(row))?;
            replacements.push(insert_rows(raw_body, &doc, *position, &line)?);
        }
        BacklogMutation::ReplaceRow {
            issue_number,
            agent,
            children,
        }
        | BacklogMutation::Decompose {
            issue_number,
            agent,
            children,
            ..
        } => {
            let (idx, row) = require_valid_target_row(&doc, *issue_number)?;
            let parent = row.as_valid().expect("validated parent");
            format_agent_owner_cell(agent)?;
            if parent.owner.is_some() {
                check_owner_fencing(parent, *issue_number, agent)?;
            }
            let lines = format_new_rows(&doc, children)?;
            if let BacklogMutation::Decompose {
                disposition: ParentDisposition::RescopeParent { .. },
                ..
            } = mutation
            {
                rescope_precondition = Some(RescopePrecondition {
                    owner: parent
                        .owner
                        .as_ref()
                        .map(|login| login.to_ascii_lowercase()),
                    outcome: parent.outcome.clone(),
                    prerequisites: parent.prerequisites.iter().copied().collect(),
                });
                replacements.push(insert_rows(
                    raw_body,
                    &doc,
                    InsertPosition::After(*issue_number),
                    &lines,
                )?);
            } else {
                replacements.push((row.raw.line_start, row.raw.content_end, lines));
                removed_target_row = true;
                removed_row_index = Some(idx);
            }
        }
        BacklogMutation::UpdatePrerequisites { .. } => {}
        BacklogMutation::Claim {
            issue_number,
            agent,
        } => {
            let formatted_owner = format_agent_owner_cell(agent)?;
            check_claim_precondition(&doc, *issue_number, agent, conwip_limit)?;
            let (idx, row) = require_valid_target_row(&doc, *issue_number)?;
            let rewritten = rewrite_row_with_cell_edits(
                raw_body,
                &row.raw,
                &[
                    (doc.columns.owner, formatted_owner),
                    (doc.columns.outcome, OUTCOME_IN_PROGRESS.to_string()),
                ],
            );
            replacements.push((row.raw.line_start, row.raw.content_end, rewritten));
            expected_modified_indices.insert(idx);
        }
        BacklogMutation::ReconcileHandoff {
            issue_number,
            pr_number,
            stale,
        } => {
            let (idx, row) = require_valid_target_row(&doc, *issue_number)?;
            let valid = row.as_valid().expect("valid target row");
            let previous = if *stale {
                outcome_ready_for_human_merge(*pr_number)
            } else {
                outcome_stale_handoff(*pr_number)
            };
            if valid.owner.is_some() || valid.outcome != previous {
                return Err(BacklogPatchError::HandoffChanged {
                    issue_number: *issue_number,
                });
            }
            let outcome = mutation
                .expected_outcome_logical()
                .expect("handoff outcome");
            let rewritten =
                rewrite_row_with_cell_edits(raw_body, &row.raw, &[(doc.columns.outcome, outcome)]);
            replacements.push((row.raw.line_start, row.raw.content_end, rewritten));
            expected_modified_indices.insert(idx);
        }
        BacklogMutation::UpdateOutcome {
            issue_number,
            agent,
            outcome,
        } => {
            let (idx, row) = require_valid_target_row(&doc, *issue_number)?;
            let valid = row
                .as_valid()
                .expect("require_valid_target_row guarantees a valid row");
            check_owner_fencing(valid, *issue_number, agent)?;
            let sanitized = sanitize_agent_outcome(outcome);
            let rewritten = rewrite_row_with_cell_edits(
                raw_body,
                &row.raw,
                &[(doc.columns.outcome, sanitized)],
            );
            replacements.push((row.raw.line_start, row.raw.content_end, rewritten));
            expected_modified_indices.insert(idx);
        }
        BacklogMutation::Release {
            issue_number,
            agent,
            outcome,
        } => {
            let (idx, row) = require_valid_target_row(&doc, *issue_number)?;
            let valid = row
                .as_valid()
                .expect("require_valid_target_row guarantees a valid row");
            check_owner_fencing(valid, *issue_number, agent)?;
            let sanitized = sanitize_agent_outcome(outcome);
            let rewritten = rewrite_row_with_cell_edits(
                raw_body,
                &row.raw,
                &[
                    (doc.columns.owner, String::new()),
                    (doc.columns.outcome, sanitized),
                ],
            );
            replacements.push((row.raw.line_start, row.raw.content_end, rewritten));
            expected_modified_indices.insert(idx);
        }
        BacklogMutation::Complete { issue_number }
        | BacklogMutation::ReconcileComplete { issue_number } => {
            // Fail safe if any row carrying target issue_number is malformed or duplicated.
            if let Some((_, row)) = doc.find_row_by_issue(*issue_number)
                && let Some(malformed) = row.as_malformed()
            {
                return Err(BacklogPatchError::MalformedTargetRow {
                    issue_number: *issue_number,
                    row_index: row.raw.row_index,
                    raw_issue: malformed.raw_issue.clone(),
                    reason: malformed.reason.clone(),
                });
            }

            if let Some((idx, row, _)) = doc.find_valid_row(*issue_number) {
                replacements.push((row.raw.line_start, row.raw.line_end, String::new()));
                removed_target_row = true;
                removed_row_index = Some(idx);
            }

            // ADR 0019 Section 3: in `native` mode, remove the completed row only without
            // rewriting Markdown `Prerequisite` cells.
            if complete_options.dependency_source != DependencySource::Native {
                for (idx, row) in doc.rows.iter().enumerate() {
                    if removed_row_index == Some(idx) {
                        continue;
                    }
                    let Some(valid) = row.as_valid() else {
                        continue;
                    };
                    let blocked_by_native = complete_options.dependency_source
                        == DependencySource::Merged
                        && complete_options
                            .native_still_blocked_issues
                            .contains(&valid.issue_number);

                    if valid.prerequisites.contains(issue_number) {
                        let remaining: Vec<_> = valid
                            .prerequisites
                            .iter()
                            .copied()
                            .filter(|&p| p != *issue_number)
                            .collect();
                        let new_prereq = format_prerequisites(&remaining);
                        let mut edits = vec![(doc.columns.prerequisite, new_prereq)];
                        if should_unblock_on_complete(valid, *issue_number) && !blocked_by_native {
                            edits.push((
                                doc.columns.outcome,
                                OUTCOME_READY_FOR_IMPLEMENTATION.to_string(),
                            ));
                            unblocked_dependent_issues.push(valid.issue_number);
                        }
                        let rewritten = rewrite_row_with_cell_edits(raw_body, &row.raw, &edits);
                        replacements.push((row.raw.line_start, row.raw.content_end, rewritten));
                        expected_modified_indices.insert(idx);
                        updated_dependent_issues.push(valid.issue_number);
                    } else if previously_unblocked.contains(&valid.issue_number)
                        && is_stale_unblocked(valid)
                        && !blocked_by_native
                    {
                        let edits = [(
                            doc.columns.outcome,
                            OUTCOME_READY_FOR_IMPLEMENTATION.to_string(),
                        )];
                        let rewritten = rewrite_row_with_cell_edits(raw_body, &row.raw, &edits);
                        replacements.push((row.raw.line_start, row.raw.content_end, rewritten));
                        expected_modified_indices.insert(idx);
                        updated_dependent_issues.push(valid.issue_number);
                        unblocked_dependent_issues.push(valid.issue_number);
                        reapplied_unblocked_issues.push(valid.issue_number);
                    }
                }
            }
        }
    }

    let expected_prerequisites = prerequisite_rewrites(&doc, mutation)?;
    if !expected_prerequisites.is_empty() {
        for (row, valid) in doc.valid_rows() {
            let Some(refs) = expected_prerequisites.get(&valid.issue_number) else {
                continue;
            };
            let mut edits = Vec::new();
            if let BacklogMutation::Decompose {
                issue_number,
                disposition: ParentDisposition::RescopeParent { outcome, .. },
                ..
            } = mutation
                && valid.issue_number == *issue_number
            {
                edits.push((doc.columns.outcome, sanitize_agent_outcome(outcome)));
            }
            if *refs != valid.prerequisites {
                edits.push((doc.columns.prerequisite, format_prerequisites(refs)));
                updated_dependent_issues.push(valid.issue_number);
            }
            if !edits.is_empty() {
                let rewritten = rewrite_row_with_cell_edits(raw_body, &row.raw, &edits);
                replacements.push((row.raw.line_start, row.raw.content_end, rewritten));
                expected_modified_indices.insert(row.raw.row_index);
            }
        }
    }
    let candidate = apply_byte_replacements(raw_body, &replacements);
    let changed = candidate != raw_body;

    let candidate_doc = verify_patch_structure(
        raw_body,
        &doc,
        &candidate,
        repo,
        mutation,
        &PatchExpectations {
            removed_row_index,
            modified_indices: &expected_modified_indices,
            unblocked_dependent_issues: &unblocked_dependent_issues,
        },
    )?;

    let preserved_malformed_rows = doc
        .malformed_rows()
        .map(|(row, m)| (row.raw.row_index, m.raw_issue.clone(), m.reason.clone()))
        .collect();

    require_verified(verify_with_expectations(
        &candidate_doc,
        mutation,
        &unblocked_dependent_issues,
        complete_options.dependency_source,
        Some(&expected_prerequisites),
    ))?;
    Ok(PatchedBacklog {
        body: candidate,
        changed,
        removed_target_row,
        updated_dependent_issues,
        expected_prerequisites,
        rescope_precondition,
        unblocked_dependent_issues,
        reapplied_unblocked_issues,
        preserved_malformed_rows,
    })
}

fn is_blocked_on_prerequisites(outcome: &str) -> bool {
    outcome
        .trim()
        .eq_ignore_ascii_case(OUTCOME_BLOCKED_ON_PREREQUISITES)
}

/// Returns `true` when `valid` is an unowned row currently in `Blocked on prerequisites` whose
/// sole Markdown `Prerequisite` entry is `completed_issue` (ADR 0004 & ADR 0019 Section 3).
#[must_use]
pub fn should_unblock_on_complete(valid: &ValidBacklogRow, completed_issue: u64) -> bool {
    // Keep the non-empty guard so this predicate is self-contained and does not vacuously
    // match rows with empty prerequisites.
    valid.owner.is_none()
        && is_blocked_on_prerequisites(&valid.outcome)
        && !valid.prerequisites.is_empty()
        && valid.prerequisites.iter().all(|&p| p == completed_issue)
}

/// Returns `true` when `valid` is an unowned row with no remaining Markdown prerequisites whose
/// `Outcome` is still `Blocked on prerequisites`.
#[must_use]
pub fn is_stale_unblocked(valid: &ValidBacklogRow) -> bool {
    valid.prerequisites.is_empty()
        && valid.owner.is_none()
        && is_blocked_on_prerequisites(&valid.outcome)
}

fn require_valid_target_row(
    doc: &BacklogDocument,
    issue_number: u64,
) -> Result<(usize, &BacklogRow), BacklogPatchError> {
    let Some((idx, row)) = doc.find_row_by_issue(issue_number) else {
        return Err(BacklogPatchError::RowNotFound { issue_number });
    };
    if let Some(malformed) = row.as_malformed() {
        return Err(BacklogPatchError::MalformedTargetRow {
            issue_number,
            row_index: row.raw.row_index,
            raw_issue: malformed.raw_issue.clone(),
            reason: malformed.reason.clone(),
        });
    }
    Ok((idx, row))
}

fn apply_byte_replacements(raw: &str, replacements: &[(usize, usize, String)]) -> String {
    if replacements.is_empty() {
        return raw.to_string();
    }
    let mut sorted: Vec<&(usize, usize, String)> = replacements.iter().collect();
    sorted.sort_by_key(|(start, _, _)| *start);

    let mut out = String::with_capacity(raw.len());
    let mut cursor = 0usize;
    for (start, end, replacement) in sorted {
        out.push_str(&raw[cursor..*start]);
        out.push_str(replacement);
        cursor = *end;
    }
    out.push_str(&raw[cursor..]);
    out
}

/// Expected row-level changes produced by a surgical backlog patch, passed into
/// [`verify_patch_invariants`] so pre-write verification checks the exact changes
/// emitted by the patcher without recomputing patch rules.
#[derive(Debug, Clone, Copy)]
pub struct PatchExpectations<'a> {
    pub removed_row_index: Option<usize>,
    pub modified_indices: &'a BTreeSet<usize>,
    pub unblocked_dependent_issues: &'a [u64],
}

/// Pre-write invariant self-check per ADR 0004 Section 2:
/// re-parses the candidate output and verifies byte-for-byte preservation outside modified rows,
/// no unintended row edits, and no newly introduced schema or row-malformed errors.
pub fn verify_patch_invariants(
    original_body: &str,
    original_doc: &BacklogDocument,
    candidate_body: &str,
    repo: Option<&str>,
    mutation: &BacklogMutation,
    expectations: &PatchExpectations<'_>,
) -> Result<(), BacklogPatchError> {
    let candidate_doc = verify_patch_structure(
        original_body,
        original_doc,
        candidate_body,
        repo,
        mutation,
        expectations,
    )?;
    require_verified(verify_with_expectations(
        &candidate_doc,
        mutation,
        expectations.unblocked_dependent_issues,
        DependencySource::Table,
        Some(&prerequisite_rewrites(original_doc, mutation)?),
    ))
}

fn verify_patch_structure(
    original_body: &str,
    original_doc: &BacklogDocument,
    candidate_body: &str,
    repo: Option<&str>,
    mutation: &BacklogMutation,
    expectations: &PatchExpectations<'_>,
) -> Result<BacklogDocument, BacklogPatchError> {
    let new_doc = parse_backlog_document(candidate_body, repo).map_err(|e| {
        BacklogPatchError::InvariantViolation(format!("re-parse produced schema error: {e}"))
    })?;

    if original_body[..original_doc.table_start] != candidate_body[..new_doc.table_start] {
        return Err(BacklogPatchError::InvariantViolation(
            "prefix prose before backlog table changed".to_string(),
        ));
    }
    let inserted = mutation.inserted_rows();
    let unchanged = |start, end, new_start, new_end| {
        let original = &original_body[start..end];
        let candidate: &str = &candidate_body[new_start..new_end];
        original == candidate
            || (!inserted.is_empty()
                && end == original_body.len()
                && !original_body.ends_with('\n')
                && candidate.strip_suffix(original_doc.line_ending.as_str()) == Some(original))
    };
    if !unchanged(
        original_doc.header_line_start,
        original_doc.separator_line_end,
        new_doc.header_line_start,
        new_doc.separator_line_end,
    ) {
        return Err(BacklogPatchError::InvariantViolation(
            "header or separator row changed".to_string(),
        ));
    }
    if original_body[original_doc.table_end..] != candidate_body[new_doc.table_end..] {
        return Err(BacklogPatchError::InvariantViolation(
            "suffix prose after backlog table changed".to_string(),
        ));
    }

    let expected_row_count = original_doc
        .rows
        .len()
        .saturating_sub(usize::from(expectations.removed_row_index.is_some()))
        + inserted.len();
    if new_doc.rows.len() != expected_row_count {
        return Err(BacklogPatchError::InvariantViolation(format!(
            "row count mismatch: expected {expected_row_count}, got {}",
            new_doc.rows.len()
        )));
    }

    let start = match mutation {
        BacklogMutation::InsertRow { position, .. } => position.index(original_doc)?,
        BacklogMutation::Decompose {
            issue_number,
            disposition: ParentDisposition::RescopeParent { .. },
            ..
        } => InsertPosition::After(*issue_number).index(original_doc)?,
        BacklogMutation::ReplaceRow { issue_number, .. }
        | BacklogMutation::Decompose { issue_number, .. } => {
            InsertPosition::Before(*issue_number).index(original_doc)?
        }
        _ => 0,
    };
    let end = start + inserted.len();
    if !new_doc.rows.get(start..end).is_some_and(|rows| {
        rows.iter().zip(inserted).all(|(row, child)| {
            row.as_valid()
                .is_some_and(|v| v.issue_number == child.issue_number && v.owner.is_none())
        })
    }) {
        return Err(BacklogPatchError::InvariantViolation(
            "invalid inserted rows or priority order".into(),
        ));
    }
    let mut retained = new_doc.rows[..start].iter().chain(&new_doc.rows[end..]);
    for (orig_idx, orig_row) in original_doc.rows.iter().enumerate() {
        if expectations.removed_row_index == Some(orig_idx) {
            continue;
        }
        let new_row = retained.next().ok_or_else(|| {
            BacklogPatchError::InvariantViolation(format!(
                "missing retained row at index {orig_idx}"
            ))
        })?;

        if !expectations.modified_indices.contains(&orig_idx) {
            if !unchanged(
                orig_row.raw.line_start,
                orig_row.raw.line_end,
                new_row.raw.line_start,
                new_row.raw.line_end,
            ) {
                return Err(BacklogPatchError::InvariantViolation(format!(
                    "untouched row index {orig_idx} changed unexpectedly"
                )));
            }
        } else if let Some(malformed) = new_row.as_malformed() {
            return Err(BacklogPatchError::InvariantViolation(format!(
                "modified row index {orig_idx} became malformed ({})",
                malformed.reason.reason_code()
            )));
        }
    }

    Ok(new_doc)
}

fn require_verified(verification: VerificationOutcome) -> Result<(), BacklogPatchError> {
    match verification {
        VerificationOutcome::Verified => Ok(()),
        VerificationOutcome::Failed { details } => Err(BacklogPatchError::InvariantViolation(
            format!("candidate body failed semantic verification: {details}"),
        )),
        VerificationOutcome::SchemaError(e) => Err(BacklogPatchError::InvariantViolation(format!(
            "candidate body schema error: {e}"
        ))),
    }
}

// ---------- Semantic post-write verification & conflict preconditions (ADR 0004 Section 5) ----------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerificationOutcome {
    Verified,
    Failed { details: String },
    SchemaError(BacklogSchemaError),
}

impl PatchedBacklog {
    /// Verify against the exact targets of this write, including prerequisite sets and
    /// completion outcomes that cannot be reconstructed from a concurrent editor's snapshot.
    #[must_use]
    pub fn verify(
        &self,
        body: &str,
        repo: Option<&str>,
        mutation: &BacklogMutation,
        source: DependencySource,
    ) -> VerificationOutcome {
        let doc = match parse_backlog_document(body, repo) {
            Ok(doc) => doc,
            Err(e) => return VerificationOutcome::SchemaError(e),
        };
        verify_with_expectations(
            &doc,
            mutation,
            &self.unblocked_dependent_issues,
            source,
            Some(&self.expected_prerequisites),
        )
    }

    /// A retry may pick up new dependents, but must not silently lose a previously targeted
    /// row when a human deletes it or replaces the old reference with something else.
    /// A rescope also requires the original parent owner, outcome and prerequisite set.
    pub fn retry_precondition(
        &self,
        body: &str,
        repo: Option<&str>,
        mutation: &BacklogMutation,
        conwip: Option<ClaimConwipLimit>,
        source: DependencySource,
    ) -> ConflictPrecondition {
        if let BacklogMutation::UpdatePrerequisites { old, .. } = mutation
            && let Ok(doc) = parse_backlog_document(body, repo)
        {
            for (&target, expected) in &self.expected_prerequisites {
                if !doc.find_valid_row(target).is_some_and(|(_, _, row)| {
                    row.prerequisites.contains(old) || same_refs(&row.prerequisites, expected)
                }) {
                    return ConflictPrecondition::HumanSuperseded {
                        details: format!("row #{target} or its prerequisites were superseded"),
                    };
                }
            }
        }
        let result =
            check_conflict_retry_precondition_with_options(body, repo, mutation, conwip, source);
        if let ConflictPrecondition::Reapply(candidate) = &result
            && candidate.rescope_precondition != self.rescope_precondition
        {
            return ConflictPrecondition::HumanSuperseded {
                details: format!(
                    "parent #{} owner, outcome or prerequisites changed",
                    mutation.issue_number()
                ),
            };
        }
        result
    }
}

fn same_refs(actual: &[u64], expected: &[u64]) -> bool {
    actual.iter().collect::<BTreeSet<_>>() == expected.iter().collect::<BTreeSet<_>>()
}

fn verify_table_edit(
    doc: &BacklogDocument,
    mutation: &BacklogMutation,
    expected: Option<&BTreeMap<u64, Vec<u64>>>,
) -> Result<(), String> {
    if let Some((_, duplicate)) = doc
        .malformed_rows()
        .find(|(_, row)| matches!(row.reason, RowMalformedReason::DuplicateIssueNumber { .. }))
    {
        return Err(format!("duplicate issue number {}", duplicate.raw_issue));
    }
    doc.verify_acyclic(&BTreeMap::new())?;
    let parent = mutation.issue_number();
    match mutation {
        BacklogMutation::Decompose {
            agent,
            disposition: ParentDisposition::RescopeParent { .. },
            ..
        } => {
            let Some((_, _, row)) = doc.find_valid_row(parent) else {
                return Err(format!("rescoped parent #{parent} missing or malformed"));
            };
            if (row.owner.is_some() && check_owner_fencing(row, parent, agent).is_err())
                || Some(&row.outcome) != mutation.expected_outcome_logical().as_ref()
            {
                return Err(format!(
                    "rescoped parent #{parent} owner or outcome mismatch"
                ));
            }
        }
        BacklogMutation::ReplaceRow { .. } | BacklogMutation::Decompose { .. } => {
            if doc.find_row_by_issue(parent).is_some() {
                return Err(format!("replaced parent #{parent} still present"));
            }
            if matches!(mutation, BacklogMutation::Decompose { .. })
                && doc
                    .valid_rows()
                    .any(|(_, row)| row.prerequisites.contains(&parent))
            {
                return Err(format!(
                    "remaining prerequisite on replaced parent #{parent}"
                ));
            }
        }
        _ => {}
    }
    for child in mutation.inserted_rows() {
        let number = child.issue_number;
        let Some((_, _, row)) = doc.find_valid_row(number) else {
            return Err(format!("inserted row #{number} missing or malformed"));
        };
        if (!matches!(mutation, BacklogMutation::InsertRow { .. }) && row.owner.is_some())
            || !same_refs(&row.prerequisites, &child.prerequisites)
        {
            return Err(format!(
                "inserted row #{number} owner or prerequisites mismatch"
            ));
        }
    }
    if matches!(
        mutation,
        BacklogMutation::UpdatePrerequisites { .. } | BacklogMutation::Decompose { .. }
    ) {
        let expected = expected.ok_or("prerequisite verification requires the original patch")?;
        for (&number, refs) in expected {
            if !doc
                .find_valid_row(number)
                .is_some_and(|(_, _, row)| same_refs(&row.prerequisites, refs))
            {
                return Err(format!(
                    "row #{number} missing, malformed or prerequisites changed"
                ));
            }
        }
    }
    Ok(())
}

/// Evaluates ADR 0004 Section 5 semantic post-write verification predicates.
///
/// Use [`PatchedBacklog::verify`] for prerequisite rewrites, decomposition and completion
/// with unblocked dependents. Rewrites fail closed without their pre-write expectations.
#[must_use]
pub fn verify_backlog_mutation(
    body: &str,
    repo: Option<&str>,
    mutation: &BacklogMutation,
) -> VerificationOutcome {
    match parse_backlog_document(body, repo) {
        Ok(doc) => verify_with_expectations(&doc, mutation, &[], DependencySource::Table, None),
        Err(e) => VerificationOutcome::SchemaError(e),
    }
}

fn verify_with_expectations(
    doc: &BacklogDocument,
    mutation: &BacklogMutation,
    unblocked: &[u64],
    source: DependencySource,
    expected: Option<&BTreeMap<u64, Vec<u64>>>,
) -> VerificationOutcome {
    match mutation {
        BacklogMutation::InsertRow { .. }
        | BacklogMutation::ReplaceRow { .. }
        | BacklogMutation::UpdatePrerequisites { .. }
        | BacklogMutation::Decompose { .. } => match verify_table_edit(doc, mutation, expected) {
            Ok(()) => VerificationOutcome::Verified,
            Err(details) => VerificationOutcome::Failed { details },
        },
        BacklogMutation::Claim {
            issue_number,
            agent,
        } => {
            let expected_agent = normalize_login_for_compare(agent);
            let Some((_, _, row)) = doc.find_valid_row(*issue_number) else {
                return VerificationOutcome::Failed {
                    details: format!("row #{issue_number} missing or malformed after claim"),
                };
            };
            let owner_matches = row
                .owner
                .as_deref()
                .is_some_and(|o| o.eq_ignore_ascii_case(&expected_agent));
            if owner_matches && row.outcome == OUTCOME_IN_PROGRESS {
                VerificationOutcome::Verified
            } else {
                VerificationOutcome::Failed {
                    details: format!(
                        "row #{issue_number} has owner={:?}, outcome={:?} (expected @{expected_agent}, {OUTCOME_IN_PROGRESS:?})",
                        row.owner, row.outcome
                    ),
                }
            }
        }
        BacklogMutation::UpdateOutcome {
            issue_number,
            agent,
            ..
        } => {
            let expected_agent = normalize_login_for_compare(agent);
            let expected_outcome = mutation.expected_outcome_logical().unwrap_or_default();
            let Some((_, _, row)) = doc.find_valid_row(*issue_number) else {
                return VerificationOutcome::Failed {
                    details: format!(
                        "row #{issue_number} missing or malformed after outcome update"
                    ),
                };
            };
            let owner_matches = row
                .owner
                .as_deref()
                .is_some_and(|o| o.eq_ignore_ascii_case(&expected_agent));
            if owner_matches && row.outcome == expected_outcome {
                VerificationOutcome::Verified
            } else {
                VerificationOutcome::Failed {
                    details: format!(
                        "row #{issue_number} has owner={:?}, outcome={:?} (expected @{expected_agent}, {expected_outcome:?})",
                        row.owner, row.outcome
                    ),
                }
            }
        }
        BacklogMutation::ReconcileHandoff { issue_number, .. }
        | BacklogMutation::Release { issue_number, .. } => {
            let expected_outcome = mutation.expected_outcome_logical().unwrap_or_default();
            match doc.find_row_by_issue(*issue_number) {
                None if matches!(mutation, BacklogMutation::ReconcileHandoff { .. }) => {
                    VerificationOutcome::Failed {
                        details: format!("handoff row #{issue_number} missing"),
                    }
                }
                None => VerificationOutcome::Verified,
                Some((_, row)) => match row.as_valid() {
                    Some(valid) if valid.owner.is_none() && valid.outcome == expected_outcome => {
                        VerificationOutcome::Verified
                    }
                    Some(valid) => VerificationOutcome::Failed {
                        details: format!(
                            "row #{issue_number} has owner={:?}, outcome={:?} (expected empty owner, {expected_outcome:?})",
                            valid.owner, valid.outcome
                        ),
                    },
                    None => VerificationOutcome::Failed {
                        details: format!("row #{issue_number} is malformed after release"),
                    },
                },
            }
        }
        BacklogMutation::Complete { issue_number }
        | BacklogMutation::ReconcileComplete { issue_number } => {
            verify_complete_doc(doc, *issue_number, unblocked, source)
        }
    }
}

/// Evaluates ADR 0004 Section 5 semantic post-write verification for `BacklogMutation::Complete`.
///
/// `expected_unblocked_issues` scopes the unblocked `Outcome` check to the specific dependent rows
/// unblocked by the patch (typically `patched.unblocked_dependent_issues` from
/// [`patch_backlog_body`]), so unrelated pre-existing stale rows do not cause false failures.
#[must_use]
pub fn verify_complete_mutation(
    body: &str,
    repo: Option<&str>,
    issue_number: u64,
    expected_unblocked_issues: &[u64],
) -> VerificationOutcome {
    verify_complete_mutation_with_source(
        body,
        repo,
        issue_number,
        expected_unblocked_issues,
        DependencySource::Table,
    )
}

/// Evaluates ADR 0004 Section 5 & ADR 0019 Section 3 semantic post-write verification for
/// `BacklogMutation::Complete` / `ReconcileComplete` under a specific [`DependencySource`].
///
/// In `DependencySource::Native`, Markdown `Prerequisite` cells are intentionally left untouched,
/// so verification checks only that row `#<issue_number>` has been removed.
#[must_use]
pub fn verify_complete_mutation_with_source(
    body: &str,
    repo: Option<&str>,
    issue_number: u64,
    expected_unblocked_issues: &[u64],
    dependency_source: DependencySource,
) -> VerificationOutcome {
    let doc = match parse_backlog_document(body, repo) {
        Ok(d) => d,
        Err(e) => return VerificationOutcome::SchemaError(e),
    };
    verify_complete_doc(
        &doc,
        issue_number,
        expected_unblocked_issues,
        dependency_source,
    )
}

fn verify_complete_doc(
    doc: &BacklogDocument,
    issue_number: u64,
    expected_unblocked_issues: &[u64],
    dependency_source: DependencySource,
) -> VerificationOutcome {
    if doc.find_row_by_issue(issue_number).is_some() {
        return VerificationOutcome::Failed {
            details: format!("row #{issue_number} is still present after complete"),
        };
    }
    if dependency_source == DependencySource::Native {
        return VerificationOutcome::Verified;
    }
    for (_, valid) in doc.valid_rows() {
        if valid.prerequisites.contains(&issue_number) {
            return VerificationOutcome::Failed {
                details: format!(
                    "row #{} still references completed prerequisite #{issue_number}",
                    valid.issue_number
                ),
            };
        }
        if expected_unblocked_issues.contains(&valid.issue_number) && is_stale_unblocked(valid) {
            return VerificationOutcome::Failed {
                details: format!(
                    "row #{} has no remaining prerequisites and empty owner, but outcome is still {:?}",
                    valid.issue_number, valid.outcome
                ),
            };
        }
    }
    VerificationOutcome::Verified
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConflictPrecondition {
    /// Action is still valid to re-apply onto the newly fetched body.
    /// For `claim`, `prerequisites` lists the row's current prerequisites for live eligibility re-check.
    CanRetry { prerequisites: Vec<u64> },
    /// Structural edits need a full candidate to validate the resulting DAG. Reuse it under
    /// the same lease after the final ownership/TTL fence.
    Reapply(Box<PatchedBacklog>),
    /// A human explicitly superseded the row; abort without retrying (`reason_code: "human_superseded"`).
    HumanSuperseded { details: String },
    /// Repo-wide CONWIP cap was reached on the freshly fetched body during a `Claim` conflict retry.
    ConwipCapReached { active: usize, max: usize },
    /// The newly fetched body has a table-level schema error.
    SchemaError(BacklogSchemaError),
}

/// Evaluates ADR 0004 Section 5 precondition re-checks after post-write verification fails.
pub fn check_conflict_retry_precondition(
    body: &str,
    repo: Option<&str>,
    mutation: &BacklogMutation,
) -> ConflictPrecondition {
    check_conflict_retry_precondition_with_conwip(body, repo, mutation, None)
}

/// Evaluates ADR 0004 Section 5 precondition re-checks after post-write verification fails,
/// including optional repo-wide CONWIP enforcement for `BacklogMutation::Claim`.
pub fn check_conflict_retry_precondition_with_conwip(
    body: &str,
    repo: Option<&str>,
    mutation: &BacklogMutation,
    conwip_limit: Option<ClaimConwipLimit>,
) -> ConflictPrecondition {
    check_conflict_retry_precondition_with_options(
        body,
        repo,
        mutation,
        conwip_limit,
        DependencySource::Table,
    )
}

/// Evaluates ADR 0004 Section 5 & ADR 0019 Section 3 precondition re-checks after post-write
/// verification fails, respecting `dependency_source` for table prerequisite checks.
pub fn check_conflict_retry_precondition_with_options(
    body: &str,
    repo: Option<&str>,
    mutation: &BacklogMutation,
    conwip_limit: Option<ClaimConwipLimit>,
    dependency_source: DependencySource,
) -> ConflictPrecondition {
    let doc = match parse_backlog_document(body, repo) {
        Ok(d) => d,
        Err(e) => return ConflictPrecondition::SchemaError(e),
    };

    match mutation {
        BacklogMutation::InsertRow { .. }
        | BacklogMutation::ReplaceRow { .. }
        | BacklogMutation::Decompose { .. }
        | BacklogMutation::UpdatePrerequisites { .. } => {
            // A fresh plan checks anchors, parent ownership, child collisions and the final DAG.
            match patch_backlog_body(body, repo, mutation) {
                Ok(patch) => ConflictPrecondition::Reapply(Box::new(patch)),
                Err(err) => ConflictPrecondition::HumanSuperseded {
                    details: err.to_string(),
                },
            }
        }
        BacklogMutation::Claim {
            issue_number,
            agent,
        } => match check_claim_precondition(&doc, *issue_number, agent, conwip_limit) {
            Err(BacklogPatchError::RowNotFound { .. }) => ConflictPrecondition::HumanSuperseded {
                details: format!("row #{issue_number} was deleted"),
            },
            Err(BacklogPatchError::MalformedTargetRow { .. }) => {
                ConflictPrecondition::HumanSuperseded {
                    details: format!("row #{issue_number} became malformed"),
                }
            }
            Err(BacklogPatchError::AlreadyClaimed { current_owner, .. }) => {
                ConflictPrecondition::HumanSuperseded {
                    details: format!("row #{issue_number} is now owned by {current_owner:?}"),
                }
            }
            Err(BacklogPatchError::ConwipCapReached { active, max }) => {
                ConflictPrecondition::ConwipCapReached { active, max }
            }
            Err(_) => ConflictPrecondition::HumanSuperseded {
                details: format!("row #{issue_number} failed claim precondition"),
            },
            Ok(()) => {
                let Some((_, _, valid)) = doc.find_valid_row(*issue_number) else {
                    return ConflictPrecondition::HumanSuperseded {
                        details: format!("row #{issue_number} was deleted"),
                    };
                };
                if dependency_source == DependencySource::Native {
                    return ConflictPrecondition::CanRetry {
                        prerequisites: Vec::new(),
                    };
                }
                let cycles =
                    detect_prerequisite_cycles(&doc.prerequisite_edges(), &BTreeMap::new());
                if cycles.contains_key(issue_number) {
                    ConflictPrecondition::HumanSuperseded {
                        details: format!("row #{issue_number} gained cyclic prerequisites"),
                    }
                } else {
                    ConflictPrecondition::CanRetry {
                        prerequisites: valid.prerequisites.clone(),
                    }
                }
            }
        },
        BacklogMutation::UpdateOutcome {
            issue_number,
            agent,
            ..
        } => {
            let expected_agent = normalize_login_for_compare(agent);
            match doc.find_row_by_issue(*issue_number) {
                None => ConflictPrecondition::HumanSuperseded {
                    details: format!("row #{issue_number} was deleted"),
                },
                Some((_, row)) => match row.as_valid() {
                    None => ConflictPrecondition::HumanSuperseded {
                        details: format!("row #{issue_number} became malformed"),
                    },
                    Some(valid)
                        if valid
                            .owner
                            .as_deref()
                            .is_some_and(|o| o.eq_ignore_ascii_case(&expected_agent)) =>
                    {
                        ConflictPrecondition::CanRetry {
                            prerequisites: Vec::new(),
                        }
                    }
                    Some(valid) => ConflictPrecondition::HumanSuperseded {
                        details: format!(
                            "row #{issue_number} ownership changed to {:?}",
                            valid.owner
                        ),
                    },
                },
            }
        }
        BacklogMutation::ReconcileHandoff { .. } => ConflictPrecondition::HumanSuperseded {
            details: "handoff retries require fresh live evidence".into(),
        },
        BacklogMutation::Release {
            issue_number,
            agent,
            ..
        } => {
            let expected_agent = normalize_login_for_compare(agent);
            match doc.find_row_by_issue(*issue_number) {
                None => ConflictPrecondition::CanRetry {
                    prerequisites: Vec::new(),
                },
                Some((_, row)) => match row.as_valid() {
                    None => ConflictPrecondition::HumanSuperseded {
                        details: format!("row #{issue_number} became malformed"),
                    },
                    Some(valid)
                        if valid
                            .owner
                            .as_deref()
                            .is_some_and(|o| o.eq_ignore_ascii_case(&expected_agent)) =>
                    {
                        ConflictPrecondition::CanRetry {
                            prerequisites: Vec::new(),
                        }
                    }
                    Some(valid) => ConflictPrecondition::HumanSuperseded {
                        details: format!("row #{issue_number} owner changed to {:?}", valid.owner),
                    },
                },
            }
        }
        BacklogMutation::Complete { issue_number }
        | BacklogMutation::ReconcileComplete { issue_number } => {
            match doc.find_row_by_issue(*issue_number) {
                Some((_, row)) if row.as_malformed().is_some() => {
                    ConflictPrecondition::HumanSuperseded {
                        details: format!("row #{issue_number} became malformed"),
                    }
                }
                _ => ConflictPrecondition::CanRetry {
                    prerequisites: Vec::new(),
                },
            }
        }
    }
}

fn normalize_login_for_compare(login: &str) -> String {
    login
        .trim()
        .trim_matches('`')
        .trim_start_matches('@')
        .to_string()
}

/// Repository-scoped evidence for optional Issue Type writes, reused on config reloads.
#[derive(Debug, Clone)]
pub enum IssueTypeCatalog {
    Personal,
    Organization(BTreeSet<String>),
    OrganizationUnavailable(String),
}

impl IssueTypeCatalog {
    pub fn fallback(
        &self,
        config: &crate::config::IssueTypesConfig,
    ) -> Option<BacklogCapabilityUnavailableFields> {
        if !config.enabled {
            return None;
        }
        let (repo_owner_type, details) = match self {
            Self::Personal => (
                RepoOwnerType::User,
                "Issue Types require an organization repository".into(),
            ),
            Self::OrganizationUnavailable(reason) => (RepoOwnerType::Organization, reason.clone()),
            Self::Organization(names) => {
                let missing = config
                    .followup_map
                    .values()
                    .find(|name| !names.contains(*name))?;
                (
                    RepoOwnerType::Organization,
                    format!("organization Issue Type '{missing}' is missing or disabled"),
                )
            }
        };
        Some(BacklogCapabilityUnavailableFields {
            capability: BacklogCapability::IssueTypes,
            repo_owner_type,
            fallback: "labels".into(),
            details,
        })
    }
}

/// Host GitHub work-graph capabilities discovered via capability probing (ADR 0019 Section 6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkGraphCapabilities {
    pub repo_owner_type: RepoOwnerType,
    pub blocked_by: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_by_unavailable_reason: Option<String>,
}

impl WorkGraphCapabilities {
    /// Returns the human-readable unavailability reason when `blocked_by` is unsupported.
    pub fn blocked_by_reason_or_default(&self) -> &str {
        self.blocked_by_unavailable_reason
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("GraphQL Issue.blockedBy is not supported by the target GitHub host")
    }
}

/// Per-edge outcome reported by `fabrica backlog sync-dependencies` (ADR 0019 Section 7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncDependencyStatus {
    AlreadyExists,
    WouldCreate,
    Created,
    Skipped,
    Failed,
}

impl SyncDependencyStatus {
    pub const fn badge(self) -> &'static str {
        match self {
            Self::AlreadyExists => "ALREADY_EXISTS",
            Self::WouldCreate => "WOULD_CREATE",
            Self::Created => "CREATED",
            Self::Skipped => "SKIPPED",
            Self::Failed => "FAILED",
        }
    }
}

/// Outcome for a single `(issue_number, prerequisite_number)` dependency edge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncDependencyEdgeReport {
    pub issue_number: u64,
    pub prerequisite_number: u64,
    pub status: SyncDependencyStatus,
    pub message: String,
}

/// Aggregate counts across all evaluated dependency edges.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncDependenciesSummary {
    pub total_edges: usize,
    pub already_exists: usize,
    pub would_create: usize,
    pub created: usize,
    pub skipped: usize,
    pub failed: usize,
}

impl SyncDependenciesSummary {
    pub fn from_edges(edges: &[SyncDependencyEdgeReport]) -> Self {
        let mut summary = Self {
            total_edges: edges.len(),
            ..Self::default()
        };
        for edge in edges {
            match edge.status {
                SyncDependencyStatus::AlreadyExists => summary.already_exists += 1,
                SyncDependencyStatus::WouldCreate => summary.would_create += 1,
                SyncDependencyStatus::Created => summary.created += 1,
                SyncDependencyStatus::Skipped => summary.skipped += 1,
                SyncDependencyStatus::Failed => summary.failed += 1,
            }
        }
        summary
    }
}

/// Structured report emitted by `fabrica backlog sync-dependencies [--apply]` (ADR 0019 Section 7).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncDependenciesReport {
    pub ok: bool,
    pub dry_run: bool,
    pub repo: String,
    pub backlog_issue: Option<u64>,
    pub malformed_rows_skipped: usize,
    pub edges: Vec<SyncDependencyEdgeReport>,
    pub summary: SyncDependenciesSummary,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl SyncDependenciesReport {
    pub fn render_json(&self, redactor: &SecretRedactor) -> String {
        let raw = serde_json::to_string_pretty(self).unwrap_or_else(|_| "{}".to_string());
        redactor.redact(&raw)
    }

    pub fn render_pretty(&self, redactor: &SecretRedactor) -> String {
        let mut out = String::new();
        let mode = if self.dry_run { "dry-run" } else { "apply" };
        let _ = writeln!(out, "Fabrica Backlog Sync Dependencies ({mode})");
        if !self.repo.is_empty() {
            let _ = writeln!(out, "  Repo:    {}", self.repo);
        }
        if let Some(issue) = self.backlog_issue {
            let _ = writeln!(out, "  Backlog: #{issue}");
        }
        if self.malformed_rows_skipped > 0 {
            let _ = writeln!(
                out,
                "  Skipped: {} malformed backlog row(s)",
                self.malformed_rows_skipped
            );
        }
        if let Some(err) = &self.error {
            let _ = writeln!(out);
            let _ = writeln!(out, "Error: {err}");
            return redactor.redact(&out);
        }
        let _ = writeln!(out);
        if self.edges.is_empty() {
            let _ = writeln!(
                out,
                "  (no Markdown Prerequisite edges found in valid backlog rows)"
            );
        } else {
            for edge in &self.edges {
                let _ = writeln!(
                    out,
                    "  [{}] #{} <- #{}: {}",
                    edge.status.badge(),
                    edge.issue_number,
                    edge.prerequisite_number,
                    edge.message
                );
            }
        }
        let _ = writeln!(out);
        let _ = writeln!(
            out,
            "Summary: total={}, created={}, would_create={}, already_exists={}, skipped={}, failed={}",
            self.summary.total_edges,
            self.summary.created,
            self.summary.would_create,
            self.summary.already_exists,
            self.summary.skipped,
            self.summary.failed,
        );
        if self.dry_run && self.summary.would_create > 0 {
            let _ = writeln!(
                out,
                "Re-run with --apply to create missing native blocked_by links (Backlog Issue Markdown is never modified)."
            );
        }
        redactor.redact(&out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EDIT_TABLE: &str = "Before\r\n\
| Note | Work item | # | Owner | Subsystems | Prerequisite | Outcome |\r\n\
|---|---|---|---|---|---|---|\r\n\
|  retain  | #1 Parent |1|@Agent-A| `api` | None | Open |\r\n\
| a\\|b | #2 Next |2| | api |#8, #1, #7| Pending |\r\n\
| typo | #3 Invalid |3| | api |???| Pending |\r\n\
\r\nAfter";

    fn child(issue_number: u64, prerequisites: &[u64]) -> NewBacklogRow {
        NewBacklogRow {
            issue_number,
            title: "A | B".into(),
            subsystems: vec!["api".into()],
            outcome: "Ready".into(),
            prerequisites: prerequisites.to_vec(),
        }
    }

    #[test]
    fn insert_row_respects_anchors_column_order_and_eof() {
        let line = "| | #4 A \\| B | 4 | | `api` | #8, #9 | Ready |";
        for (position, anchor) in [
            (InsertPosition::Before(1), "|  retain"),
            (InsertPosition::After(1), "| a\\|b"),
            (InsertPosition::EndOfTable, "\r\nAfter"),
        ] {
            let mutation = BacklogMutation::InsertRow {
                position,
                row: child(4, &[8, 9, 8]),
            };
            let patch = patch_backlog_body(EDIT_TABLE, None, &mutation).unwrap();
            assert_eq!(
                patch.body,
                EDIT_TABLE.replace(anchor, &format!("{line}\r\n{anchor}"))
            );
            assert_eq!(
                verify_backlog_mutation(&patch.body.replace("#8, #9", "#9 #8"), None, &mutation),
                VerificationOutcome::Verified
            );
            assert!(matches!(
                verify_backlog_mutation(&patch.body.replace("#8, #9", "#9"), None, &mutation),
                VerificationOutcome::Failed { .. }
            ));
        }
        let mutation = BacklogMutation::InsertRow {
            position: InsertPosition::EndOfTable,
            row: child(4, &[8, 9]),
        };
        for input in [
            EDIT_TABLE.split("\r\n\r\n").next().unwrap(),
            EDIT_TABLE.split("\r\n|  retain").next().unwrap(),
        ] {
            assert_eq!(
                patch_backlog_body(input, None, &mutation).unwrap().body,
                format!("{input}\r\n{line}")
            );
        }
    }

    #[test]
    fn replace_row_checks_ownership_duplicates_malformed_targets_and_cycles() {
        let replace = |issue_number, children| BacklogMutation::ReplaceRow {
            issue_number,
            agent: "agent-a".into(),
            children,
        };
        let mutation = replace(1, vec![child(4, &[]), child(5, &[4])]);
        let patch = patch_backlog_body(EDIT_TABLE, None, &mutation).unwrap();
        assert_eq!(patch.body, EDIT_TABLE.replace(
            "|  retain  | #1 Parent |1|@Agent-A| `api` | None | Open |",
            "| | #4 A \\| B | 4 | | `api` | None | Ready |\r\n| | #5 A \\| B | 5 | | `api` | #4 | Ready |"
        ));
        assert!(matches!(
            verify_backlog_mutation(
                &patch.body.replace(" 5 | |", " 5 | @other |"),
                None,
                &mutation
            ),
            VerificationOutcome::Failed { .. }
        ));
        assert!(matches!(
            patch_backlog_body(&EDIT_TABLE.replace("@Agent-A", "@other"), None, &mutation),
            Err(BacklogPatchError::NotOwnedByAgent { .. })
        ));
        for invalid in [
            replace(1, vec![]),
            replace(3, vec![child(4, &[])]),
            replace(1, vec![child(1, &[])]),
            replace(1, vec![child(3, &[])]),
            replace(1, vec![child(4, &[]), child(4, &[])]),
            replace(1, vec![child(4, &[5]), child(5, &[4])]),
            BacklogMutation::InsertRow {
                position: InsertPosition::Before(99),
                row: child(4, &[]),
            },
            BacklogMutation::InsertRow {
                position: InsertPosition::EndOfTable,
                row: child(8, &[2]),
            },
        ] {
            assert!(
                patch_backlog_body(EDIT_TABLE, None, &invalid).is_err(),
                "{invalid:?}"
            );
        }
    }

    #[test]
    fn update_prerequisites_deduplicates_and_verifies_exact_target_sets() {
        let rewrite = |targets, new| BacklogMutation::UpdatePrerequisites {
            old: 1,
            new,
            targets,
        };
        let input = EDIT_TABLE.replace("???", "#1");
        let mutation = rewrite(Some(BTreeSet::from([2])), vec![7, 6, 6, 8]);
        let patch = patch_backlog_body(&input, None, &mutation).unwrap();
        assert_eq!(patch.body, input.replace("|#8, #1, #7|", "| #8, #7, #6 |"));
        let verify = |body: &str| patch.verify(body, None, &mutation, DependencySource::Table);
        assert_eq!(
            verify(
                &patch
                    .body
                    .replace("#8, #7, #6", "6;7;8")
                    .replace("Pending", "Human")
            ),
            VerificationOutcome::Verified
        );
        for changed in [
            patch.body.replace("#8, #7, #6", "#7, #6"),
            patch.body.replace(" |2|", " |9|"),
            patch.body.replace(" |3|", " |1|"),
            patch.body.replace(" |#1|", " |#3|"),
        ] {
            assert!(matches!(
                verify(&changed),
                VerificationOutcome::Failed { .. }
            ));
        }
        let removed = patch_backlog_body(&input, None, &rewrite(None, vec![])).unwrap();
        assert_eq!(
            removed.body,
            input
                .replace("|#8, #1, #7|", "| #8, #7 |")
                .replace("|#1|", "| None |")
        );
        assert!(
            patch_backlog_body(
                EDIT_TABLE,
                None,
                &rewrite(Some(BTreeSet::from([3])), vec![])
            )
            .is_err()
        );
        assert!(patch_backlog_body(&input, None, &rewrite(None, vec![2])).is_err());
    }

    #[test]
    fn prerequisite_retry_preserves_new_refs_but_never_drops_a_superseded_target() {
        let mutation = BacklogMutation::UpdatePrerequisites {
            old: 1,
            new: vec![4],
            targets: None,
        };
        let patch = patch_backlog_body(EDIT_TABLE, None, &mutation).unwrap();
        let retry = |body: &str| {
            patch.retry_precondition(body, None, &mutation, None, DependencySource::Table)
        };
        let ConflictPrecondition::Reapply(candidate) =
            retry(&EDIT_TABLE.replace("#8, #1", "#6, #1"))
        else {
            panic!("expected fresh prerequisite rewrite");
        };
        assert!(candidate.body.contains("#6, #4, #7"));
        for fresh in [
            EDIT_TABLE.replace("#8, #1", "#6"),
            EDIT_TABLE.replace(" |2|", " |9|"),
            EDIT_TABLE.replace("???", "#3"),
            EDIT_TABLE.replace(" |3|", " |1|"),
        ] {
            assert!(matches!(
                retry(&fresh),
                ConflictPrecondition::HumanSuperseded { .. }
            ));
        }
    }

    #[test]
    fn decompose_checks_final_graph_and_both_parent_dispositions() {
        let split = |disposition, dependencies: &[u64]| BacklogMutation::Decompose {
            issue_number: 1,
            agent: "agent-a".into(),
            children: vec![child(4, dependencies)],
            disposition,
            downstream: BTreeMap::from([(2, vec![4])]),
        };
        let mutation = split(ParentDisposition::ReplaceWithChildren, &[]);
        let patch = patch_backlog_body(EDIT_TABLE, None, &mutation).unwrap();
        assert!(patch.body.contains("| #8, #4, #7 | Pending |"));
        for changed in [
            patch.body.replace("#8, #4, #7", "#4"),
            patch.body.replace("???", "#1"),
            patch.body.replace(" 4 | |", " 4 | @other |"),
        ] {
            assert!(matches!(
                patch.verify(&changed, None, &mutation, DependencySource::Table),
                VerificationOutcome::Failed { .. }
            ));
        }
        assert!(patch_backlog_body(&EDIT_TABLE.replace("???", "#1"), None, &mutation).is_err());
        assert!(
            patch_backlog_body(
                EDIT_TABLE,
                None,
                &split(ParentDisposition::ReplaceWithChildren, &[2])
            )
            .is_err()
        );

        let rescope = split(
            ParentDisposition::RescopeParent {
                outcome: "Narrow | scope".into(),
                child_prerequisites: vec![],
            },
            &[1],
        );
        let patch = patch_backlog_body(EDIT_TABLE, None, &rescope).unwrap();
        assert_eq!(
            patch.body,
            EDIT_TABLE
                .replace(
                    " Open |",
                    " Narrow \\| scope |\r\n| | #4 A \\| B | 4 | | `api` | #1 | Ready |"
                )
                .replace("|#8, #1, #7|", "| #8, #4, #7 |")
        );
        assert!(matches!(
            patch.verify(
                &patch.body.replace("Narrow", "Other"),
                None,
                &rescope,
                DependencySource::Table
            ),
            VerificationOutcome::Failed { .. }
        ));
    }

    #[test]
    fn rescope_appends_only_declared_children_and_verifies_the_full_parent_set() {
        let input = EDIT_TABLE.replace(" None ", " #8, #5 ");
        let rescope = |child_prerequisites| BacklogMutation::Decompose {
            issue_number: 1,
            agent: "agent-a".into(),
            children: vec![child(4, &[]), child(5, &[]), child(6, &[]), child(7, &[])],
            disposition: ParentDisposition::RescopeParent {
                outcome: "Narrow | scope".into(),
                child_prerequisites,
            },
            downstream: BTreeMap::from([(2, vec![1, 4])]),
        };
        let mutation = rescope(vec![6, 5, 6, 4]);
        let patch = patch_backlog_body(&input, None, &mutation).unwrap();
        assert_eq!(
            patch.body,
            input
                .replace(
                    "#8, #5 | Open |",
                    "#8, #5, #6, #4 | Narrow \\| scope |\r\n\
                     | | #4 A \\| B | 4 | | `api` | None | Ready |\r\n\
                     | | #5 A \\| B | 5 | | `api` | None | Ready |\r\n\
                     | | #6 A \\| B | 6 | | `api` | None | Ready |\r\n\
                     | | #7 A \\| B | 7 | | `api` | None | Ready |"
                )
                .replace("|#8, #1, #7|", "| #8, #1, #4, #7 |")
        );
        let verify = |refs| {
            patch.verify(
                &patch.body.replace("#8, #5, #6, #4", refs),
                None,
                &mutation,
                DependencySource::Table,
            )
        };
        assert_eq!(verify("4;6;5;8"), VerificationOutcome::Verified);
        for changed in ["#5, #6, #4", "#8, #5, #6", "#8, #5, #6, #4, #7"] {
            assert!(matches!(
                verify(changed),
                VerificationOutcome::Failed { .. }
            ));
        }
        let independent = rescope(vec![]);
        let patch =
            patch_backlog_body(&EDIT_TABLE.replace(" None ", "-"), None, &independent).unwrap();
        assert!(patch.body.contains("|-| Narrow \\| scope |"));
        assert!(matches!(
            patch.verify(
                &patch.body.replace("|-|", "|#4|"),
                None,
                &independent,
                DependencySource::Table,
            ),
            VerificationOutcome::Failed { .. }
        ));
    }

    const SAMPLE_BACKLOG: &str = "\
# Central Backlog

Human intro prose with a status legend table:

| Status | Meaning |
|--------|---------|
| Open   | Ready   |

```markdown
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 99 | #99 Example inside fenced code block | `docs` | | Example | None |
```

<!--
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 98 | #98 Example inside multi-line HTML comment | `docs` | | Example | None |
-->

| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 4 | #4 ADR: Backlog schema | `backlog`, `agent` | `@agent-alpha` | PR #25 awaiting checks/review | None |
| 9 | #9 Implement backlog parser | `backlog`, `agent` | | Blocked on prerequisites | #4, #8 |
| 12 | #12 Follow-up item | `core` | | | None |

Trailing notes stay byte-for-byte identical.
";

    #[test]
    fn parses_standard_backlog_ignoring_fences_comments_and_auxiliary_tables() {
        let doc = parse_backlog_document(SAMPLE_BACKLOG, Some("example-org/example-repo")).unwrap();
        assert_eq!(doc.line_ending, LineEnding::Lf);
        assert_eq!(doc.rows.len(), 3);
        assert_eq!(doc.count_active_backlog_items(), 1);

        let r0 = doc.rows[0].as_valid().unwrap();
        assert_eq!(r0.issue_number, 4);
        assert_eq!(r0.subsystems, vec!["backlog", "agent"]);
        assert_eq!(r0.owner.as_deref(), Some("agent-alpha"));
        assert_eq!(r0.outcome, "PR #25 awaiting checks/review");
        assert_eq!(r0.prerequisites, Vec::<u64>::new());

        let r1 = doc.rows[1].as_valid().unwrap();
        assert_eq!(r1.issue_number, 9);
        assert_eq!(r1.owner, None);
        assert_eq!(r1.prerequisites, vec![4, 8]);

        let r2 = doc.rows[2].as_valid().unwrap();
        assert_eq!(r2.issue_number, 12);
        assert_eq!(r2.outcome, "");
    }

    #[test]
    fn supports_valid_empty_table_and_tilde_fences() {
        let body = "\
~~~md
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 1 | #1 Ignored | `a` | | | None |
~~~

| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
";
        let doc = parse_backlog_document(body, None).unwrap();
        assert_eq!(doc.rows.len(), 0);
        assert_eq!(doc.count_active_backlog_items(), 0);
    }

    #[test]
    fn supports_boundary_markers_and_rejects_mismatched_or_ambiguous_tables() {
        let with_markers = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 1 | #1 Archive row | `core` | | Done | None |

<!-- fabrica:backlog:start -->
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 2 | #2 Active row | `core` | | | None |
<!-- fabrica:backlog:end -->
";
        let doc = parse_backlog_document(with_markers, None).unwrap();
        assert_eq!(doc.rows.len(), 1);
        assert_eq!(doc.rows[0].as_valid().unwrap().issue_number, 2);

        // Two tables without markers -> MultipleBacklogTables
        let ambiguous = with_markers
            .replace(BACKLOG_START_MARKER, "")
            .replace(BACKLOG_END_MARKER, "");
        assert!(matches!(
            parse_backlog_document(&ambiguous, None),
            Err(BacklogSchemaError::MultipleBacklogTables { count: 2, .. })
        ));

        // Only start marker -> MismatchedBoundaryMarkers
        let only_start = with_markers.replace(BACKLOG_END_MARKER, "");
        assert!(matches!(
            parse_backlog_document(&only_start, None),
            Err(BacklogSchemaError::MismatchedBoundaryMarkers { .. })
        ));

        // Inverted markers -> MismatchedBoundaryMarkers
        let inverted = format!("{BACKLOG_END_MARKER}\n{BACKLOG_START_MARKER}\n");
        assert!(matches!(
            parse_backlog_document(&inverted, None),
            Err(BacklogSchemaError::MismatchedBoundaryMarkers { .. })
        ));

        // Zero matching tables -> MissingBacklogTable
        assert!(matches!(
            parse_backlog_document("# Just prose\n", None),
            Err(BacklogSchemaError::MissingBacklogTable { .. })
        ));

        // Duplicate required column -> DuplicateRequiredColumn
        let dup_col = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite | Prerequisites |
|---|-----------|------------|-------|---------|--------------|---------------|
| 1 | #1 One | `a` | | | None | None |
";
        assert!(matches!(
            parse_backlog_document(dup_col, None),
            Err(BacklogSchemaError::DuplicateRequiredColumn { .. })
        ));

        // Broken separator row -> InvalidSeparatorRow
        let bad_sep = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|
| 1 | #1 One | `a` | | | None |
";
        assert!(matches!(
            parse_backlog_document(bad_sep, None),
            Err(BacklogSchemaError::InvalidSeparatorRow { .. })
        ));
    }

    #[test]
    fn tolerates_reordered_columns_extra_columns_escaped_pipes_crlf_and_omitted_outer_pipes() {
        let body = concat!(
            "Intro\r\n\r\n",
            "Notes | Prerequisites | Outcome | Owner | Subsystems | Work item | #\r\n",
            "------|---------------|---------|-------|------------|-----------|---\r\n",
            "keep me | #2, #3 | Handles a \\| b cleanly | `@agent-beta` | `a`, `b` | #7 Fix `x \\| y` | #7\r\n",
            "human note | None | | | - | #8 Bare row | 8\r\n",
        );

        let doc = parse_backlog_document(body, None).unwrap();
        assert_eq!(doc.line_ending, LineEnding::Crlf);
        assert_eq!(doc.columns.column_count, 7);
        assert_eq!(doc.rows.len(), 2);

        let r0 = doc.rows[0].as_valid().unwrap();
        assert_eq!(r0.issue_number, 7);
        assert_eq!(r0.work_item, "#7 Fix `x | y`");
        assert_eq!(r0.outcome, "Handles a | b cleanly");
        assert_eq!(r0.owner.as_deref(), Some("agent-beta"));
        assert_eq!(r0.prerequisites, vec![2, 3]);

        let r1 = doc.rows[1].as_valid().unwrap();
        assert_eq!(r1.issue_number, 8);
        assert_eq!(r1.subsystems, Vec::<String>::new());
        assert_eq!(r1.prerequisites, Vec::<u64>::new());

        // Patching row #8 wraps it with outer pipes while leaving row #7 and CRLF verbatim.
        let patched =
            patch_backlog_body(body, None, &BacklogMutation::claim(8, "agent-gamma")).unwrap();
        assert!(patched.body.contains("\r\n"));
        assert!(patched.body.contains(
            "keep me | #2, #3 | Handles a \\| b cleanly | `@agent-beta` | `a`, `b` | #7 Fix `x \\| y` | #7\r\n"
        ));
        assert!(patched.body.contains(
            "|human note | None | In progress | `@agent-gamma` | - | #8 Bare row | 8|\r\n"
        ));
    }

    #[test]
    fn marks_duplicate_and_malformed_rows_and_counts_conwip_across_all_rows() {
        let body = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 5 | #5 First dup | `a` | `@agent-a` | In progress | None |
| 5 | #5 Second dup | `a` | `@agent-b` | In progress | None |
| 6 | #99 Mismatched title | `a` | `@agent-c` | In progress | None |
| 7 | #7 Bad prereq | `a` | | | Waiting on design |
| 8 | #8 Bad owner | `a` | not a valid login | | None |
| 9 | #9 Wrong cells | `a` |
| 10 | #10 Valid row | `a` | | | None |
";
        let doc = parse_backlog_document(body, None).unwrap();
        assert_eq!(doc.rows.len(), 7);
        // Rows 5, 5, 6 all have parseable non-empty Owners -> CONWIP = 3!
        assert_eq!(doc.count_active_backlog_items(), 3);

        assert_eq!(
            doc.rows[0].as_malformed().unwrap().reason,
            RowMalformedReason::DuplicateIssueNumber { issue_number: 5 }
        );
        assert_eq!(
            doc.rows[1].as_malformed().unwrap().reason,
            RowMalformedReason::DuplicateIssueNumber { issue_number: 5 }
        );
        assert_eq!(
            doc.rows[2].as_malformed().unwrap().reason,
            RowMalformedReason::WorkItemIssueMismatch {
                row_issue: 6,
                work_item_issue: 99
            }
        );
        assert!(matches!(
            doc.rows[3].as_malformed().unwrap().reason,
            RowMalformedReason::InvalidPrerequisite { .. }
        ));
        assert_eq!(
            doc.rows[4].as_malformed().unwrap().reason,
            RowMalformedReason::InvalidOwner
        );
        assert_eq!(
            doc.rows[5].as_malformed().unwrap().reason,
            RowMalformedReason::WrongCellCount {
                expected: 6,
                actual: 3
            }
        );
        assert_eq!(doc.rows[6].as_valid().unwrap().issue_number, 10);

        // Targeted write to malformed or duplicate row fails safe.
        assert!(matches!(
            patch_backlog_body(body, None, &BacklogMutation::claim(5, "agent-z")),
            Err(BacklogPatchError::MalformedTargetRow {
                issue_number: 5,
                reason: RowMalformedReason::DuplicateIssueNumber { issue_number: 5 },
                ..
            })
        ));

        // Patching valid row #10 preserves every malformed row verbatim!
        let patched =
            patch_backlog_body(body, None, &BacklogMutation::claim(10, "agent-z")).unwrap();
        assert!(patched.body.contains("| 9 | #9 Wrong cells | `a` |\n"));
        assert!(
            patched
                .body
                .contains("| 7 | #7 Bad prereq | `a` | | | Waiting on design |\n")
        );
        assert!(
            patched
                .body
                .contains("| 10 | #10 Valid row | `a` | `@agent-z` | In progress | None |\n")
        );
    }

    #[test]
    fn handoff_correction_fences_the_unowned_row_and_exact_prior_outcome() {
        let body = "| # | Work item | Subsystems | Owner | Outcome | Prerequisite |\n|---|---|---|---|---|---|\n| 4 | #4 Test | `agent` | | Ready for human merge: PR #77 | None |\n| 8 | #8 Other | `repo` | | Ready | #4 |\n";
        let edit = |stale| BacklogMutation::ReconcileHandoff {
            issue_number: 4,
            pr_number: 77,
            stale,
        };
        let blocked = patch_backlog_body(body, None, &edit(true)).unwrap();
        assert_eq!(
            blocked.body,
            body.replace(
                &outcome_ready_for_human_merge(77),
                &outcome_stale_handoff(77)
            )
        );
        assert_eq!(
            patch_backlog_body(&blocked.body, None, &edit(false))
                .unwrap()
                .body,
            body
        );
        for changed in [
            body.replace("#77", "#79"),
            body.replace("| | Ready", "| `@other` | Ready"),
            body.replace("Ready for human merge", "Paused"),
        ] {
            assert!(matches!(
                patch_backlog_body(&changed, None, &edit(true)),
                Err(BacklogPatchError::HandoffChanged { .. })
            ));
        }
    }

    #[test]
    fn surgical_patcher_handles_all_lifecycle_transitions_and_byte_preservation() {
        let initial = "\
Intro line 1.

| # | Work item | Subsystems | Owner | Outcome | Prerequisite | Notes |
|---|-----------|------------|-------|---------|--------------|-------|
| 4 | #4 Base story | `backlog` | | Ready | None | keep   spacing |
| 9 | #9 Dependent A | `agent` | | Blocked | #4 | note A |
| 10 | #10 Dependent B | `agent` | | Blocked | #4, #8 | note B |
| 11 | #11 Malformed | `agent` | | Blocked | TBD | keep untouched |

Footer line.
";
        let repo = Some("example-org/example-repo");

        // 1. Stage 1 Tier 3 claim
        let after_claim =
            patch_backlog_body(initial, repo, &BacklogMutation::claim(4, "agent-alpha")).unwrap();
        assert!(after_claim.body.contains(
            "| 4 | #4 Base story | `backlog` | `@agent-alpha` | In progress | None | keep   spacing |\n"
        ));
        assert!(after_claim.body.starts_with("Intro line 1.\n\n"));
        assert!(after_claim.body.ends_with("\nFooter line.\n"));

        // 2. Stage 2 releases
        for (mutation, expected_outcome) in [
            (
                BacklogMutation::release_needs_clarification(4, "agent-alpha"),
                "Needs clarification",
            ),
            (
                BacklogMutation::release_already_resolved(4, "agent-alpha"),
                "Appears already resolved",
            ),
            (
                BacklogMutation::release_too_complex(4, "agent-alpha"),
                "Too complex; needs decomposition",
            ),
            (
                BacklogMutation::escalate_needs_human(4, "agent-alpha"),
                "Needs human",
            ),
            (
                BacklogMutation::handoff_human_merge(4, "agent-alpha", 77),
                "Ready for human merge: PR #77",
            ),
        ] {
            let released = patch_backlog_body(&after_claim.body, repo, &mutation).unwrap();
            let expected_row = format!(
                "| 4 | #4 Base story | `backlog` | | {expected_outcome} | None | keep   spacing |\n"
            );
            assert!(
                released.body.contains(&expected_row),
                "expected row {expected_row:?} in:\n{}",
                released.body
            );
        }

        // 3. Stage 3 PR opened (Owner preserved verbatim!)
        let after_pr = patch_backlog_body(
            &after_claim.body,
            repo,
            &BacklogMutation::pr_opened(4, "agent-alpha", 42),
        )
        .unwrap();
        assert!(after_pr.body.contains(
            "| 4 | #4 Base story | `backlog` | `@agent-alpha` | PR #42 awaiting checks/review | None | keep   spacing |\n"
        ));

        // 4. Stage 6 completion removes #4, updates #9 -> None and #10 -> #8, preserves #11 malformed verbatim!
        let after_complete =
            patch_backlog_body(&after_pr.body, repo, &BacklogMutation::complete(4)).unwrap();
        assert!(after_complete.removed_target_row);
        assert_eq!(after_complete.updated_dependent_issues, vec![9, 10]);
        assert!(!after_complete.body.contains("| 4 |"));
        assert!(
            after_complete
                .body
                .contains("| 9 | #9 Dependent A | `agent` | | Blocked | None | note A |\n")
        );
        assert!(
            after_complete
                .body
                .contains("| 10 | #10 Dependent B | `agent` | | Blocked | #8 | note B |\n")
        );
        assert!(
            after_complete
                .body
                .contains("| 11 | #11 Malformed | `agent` | | Blocked | TBD | keep untouched |\n")
        );

        // 5. Idempotent Stage 6 completion when row #4 was already manually removed
        let manual_removed = after_pr.body.replace(
            "| 4 | #4 Base story | `backlog` | `@agent-alpha` | PR #42 awaiting checks/review | None | keep   spacing |\n",
            "",
        );
        let idempotent =
            patch_backlog_body(&manual_removed, repo, &BacklogMutation::complete(4)).unwrap();
        assert!(!idempotent.removed_target_row);
        assert_eq!(idempotent.updated_dependent_issues, vec![9, 10]);
        assert!(
            idempotent
                .body
                .contains("| 9 | #9 Dependent A | `agent` | | Blocked | None | note A |\n")
        );
    }

    #[test]
    fn sanitizes_outcome_newlines_pipes_and_200_char_cap() {
        let raw = "line1\r\nline2\ncontains | pipe";
        let sanitized = sanitize_agent_outcome(raw);
        assert_eq!(sanitized, "line1 line2 contains \\| pipe");

        let long_with_pipe_at_boundary = format!("{}|", "a".repeat(199));
        let capped = sanitize_agent_outcome(&long_with_pipe_at_boundary);
        assert!(capped.chars().count() <= MAX_AGENT_OUTCOME_CHARS);
        assert!(!capped.ends_with('\\'));
        assert_eq!(capped, "a".repeat(199));
    }

    #[test]
    fn pre_write_self_check_detects_unintended_edits() {
        let orig_doc = parse_backlog_document(SAMPLE_BACKLOG, None).unwrap();
        let mutated_prefix = SAMPLE_BACKLOG.replace("Human intro", "Corrupted intro");
        let modified_indices = BTreeSet::from([2]);
        let err = verify_patch_invariants(
            SAMPLE_BACKLOG,
            &orig_doc,
            &mutated_prefix,
            None,
            &BacklogMutation::claim(12, "agent-alpha"),
            &PatchExpectations {
                removed_row_index: None,
                modified_indices: &modified_indices,
                unblocked_dependent_issues: &[],
            },
        )
        .unwrap_err();
        assert!(matches!(err, BacklogPatchError::InvariantViolation(_)));
    }

    #[test]
    fn pre_write_self_check_enforces_supplied_unblocked_issues_on_complete() {
        let original = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 19 | #19 Completed | `agent` | `@agent-alpha` | In progress | None |
| 22 | #22 Dependent | `agent` | | Blocked on prerequisites | #19 |
";
        let orig_doc = parse_backlog_document(original, None).unwrap();
        // Candidate strips #19 from #22's Prerequisite, but forgets to update Outcome.
        let stale_candidate = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 22 | #22 Dependent | `agent` | | Blocked on prerequisites | None |
";
        let modified_indices = BTreeSet::from([1]);
        let err = verify_patch_invariants(
            original,
            &orig_doc,
            stale_candidate,
            None,
            &BacklogMutation::complete(19),
            &PatchExpectations {
                removed_row_index: Some(0),
                modified_indices: &modified_indices,
                unblocked_dependent_issues: &[22],
            },
        )
        .unwrap_err();
        assert!(matches!(err, BacklogPatchError::InvariantViolation(_)));
    }

    #[test]
    fn parses_prerequisites_and_rejects_cross_repo_or_prose() {
        let repo = Some("example-org/example-repo");

        // Empty sentinels
        for sentinel in ["", "   ", "None", "none", "-", "—", "N/A", "n/a"] {
            assert_eq!(
                parse_prerequisites(sentinel, repo).unwrap(),
                Vec::<u64>::new()
            );
        }

        // Multi-item lists with deduplication preserving order
        assert_eq!(
            parse_prerequisites("#4, #8; 12 #4, ", repo).unwrap(),
            vec![4, 8, 12]
        );

        // Same-repo links (full URL, root-relative, relative)
        assert_eq!(
            parse_prerequisites(
                "[#4](https://github.com/example-org/example-repo/issues/4), [8](/example-org/example-repo/issues/8), [#9](issues/9)",
                repo
            )
            .unwrap(),
            vec![4, 8, 9]
        );

        // Reject cross-repo refs, cross-repo links, PR links, zero/negative, prose
        for invalid in [
            "other-org/other-repo#4",
            "[#4](https://github.com/other-org/other-repo/issues/4)",
            "[#4](https://github.com/example-org/example-repo/pull/4)",
            "[#4](https://github.com/example-org/example-repo/issues/5)",
            "#0",
            "0",
            "-1",
            "Waiting on design review",
            "TBD",
            "#4, TBD",
        ] {
            assert!(
                parse_prerequisites(invalid, repo).is_err(),
                "expected error for {invalid:?}"
            );
        }
    }

    #[test]
    fn detects_self_mutual_and_transitive_prerequisite_cycles() {
        let body = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 1 | #1 Self loop | `a` | | | #1 |
| 10 | #10 Mutual A | `a` | | | #11 |
| 11 | #11 Mutual B | `a` | | | #10 |
| 20 | #20 Transitive | `a` | | | #10 |
| 30 | #30 Clean | `a` | | | #99 |
";
        let doc = parse_backlog_document(body, None).unwrap();
        let cycles = detect_prerequisite_cycles(&doc.prerequisite_edges(), &BTreeMap::new());

        assert_eq!(cycles[&1].cycle_path, vec![1, 1]);
        assert_eq!(cycles[&10].cycle_path, vec![10, 11, 10]);
        assert_eq!(cycles[&11].cycle_path, vec![10, 11, 10]);
        assert_eq!(cycles[&20].cycle_path, vec![10, 11, 10]);
        assert_eq!(cycles[&20].prerequisite_ref, "#10");
        assert!(!cycles.contains_key(&30));
    }

    #[test]
    fn detects_pure_native_and_hybrid_table_native_prerequisite_cycles() {
        // Pure native cycle: #5 self-loop, #10 <-> #11, #20 -> #10 (transitive), #30 -> #99 (clean)
        let pure_native = BTreeMap::from([
            (5, vec![5]),
            (10, vec![11]),
            (11, vec![10]),
            (20, vec![10]),
            (30, vec![99]),
        ]);
        let native_cycles = detect_prerequisite_cycles(&BTreeMap::new(), &pure_native);
        assert_eq!(native_cycles[&5].cycle_path, vec![5, 5]);
        assert_eq!(native_cycles[&10].cycle_path, vec![10, 11, 10]);
        assert_eq!(native_cycles[&11].cycle_path, vec![10, 11, 10]);
        assert_eq!(native_cycles[&20].cycle_path, vec![10, 11, 10]);
        assert_eq!(native_cycles[&20].prerequisite_ref, "#10");
        assert!(!native_cycles.contains_key(&30));

        // Hybrid cycle: #10 -> #11 (table), #11 -> #12 (native), #12 -> #10 (native),
        // #25 -> #10 (table transitive), #26 -> #12 (native transitive),
        // #40 -> #41 (duplicated across table+native) -> #42 (native) (acyclic)
        let table_edges = BTreeMap::from([(10, vec![11]), (25, vec![10]), (40, vec![41])]);
        let native_edges = BTreeMap::from([
            (11, vec![12]),
            (12, vec![10]),
            (26, vec![12]),
            (40, vec![41]), // duplicate acyclic edge across table+native should deduplicate cleanly
            (41, vec![42]),
        ]);
        assert!(
            detect_prerequisite_cycles(&table_edges, &BTreeMap::new()).is_empty(),
            "table_edges alone must be acyclic"
        );
        assert!(
            detect_prerequisite_cycles(&BTreeMap::new(), &native_edges).is_empty(),
            "native_edges alone must be acyclic"
        );
        let hybrid_cycles = detect_prerequisite_cycles(&table_edges, &native_edges);
        assert_eq!(hybrid_cycles[&10].cycle_path, vec![10, 11, 12, 10]);
        assert_eq!(hybrid_cycles[&11].cycle_path, vec![10, 11, 12, 10]);
        assert_eq!(hybrid_cycles[&12].cycle_path, vec![10, 11, 12, 10]);
        assert_eq!(hybrid_cycles[&25].cycle_path, vec![10, 11, 12, 10]);
        assert_eq!(hybrid_cycles[&25].prerequisite_ref, "#10");
        assert_eq!(hybrid_cycles[&26].cycle_path, vec![10, 11, 12, 10]);
        assert_eq!(hybrid_cycles[&26].prerequisite_ref, "#12");
        assert!(!hybrid_cycles.contains_key(&40));
        assert!(!hybrid_cycles.contains_key(&41));
        assert!(!hybrid_cycles.contains_key(&42));
    }

    #[test]
    fn backlog_target_dependency_source_and_prerequisite_ref_round_trip() {
        let issue_target = BacklogTarget::Issue { issue_number: 42 };
        assert_eq!(issue_target.issue_number(), Some(42));
        assert_eq!(issue_target.telemetry_field(), ("backlog_issue", 42));
        let mut issue_fields = serde_json::Map::new();
        issue_target.insert_telemetry_fields(&mut issue_fields);
        assert_eq!(issue_fields["backlog_issue"], serde_json::json!(42));
        assert_eq!(issue_target.to_string(), "issue #42");
        let issue_json = serde_json::to_string(&issue_target).unwrap();
        assert_eq!(
            serde_json::from_str::<BacklogTarget>(&issue_json).unwrap(),
            issue_target
        );

        let project_target = BacklogTarget::ProjectV2 {
            owner: ProjectOwner::Organization("example-org".to_string()),
            number: 7,
        };
        assert_eq!(project_target.issue_number(), None);
        assert_eq!(project_target.telemetry_field(), ("project_number", 7));
        let mut project_fields = serde_json::Map::new();
        project_target.insert_telemetry_fields(&mut project_fields);
        assert_eq!(project_fields["project_number"], serde_json::json!(7));
        assert_eq!(project_target.to_string(), "project_v2 org/example-org#7");
        assert_eq!(
            ProjectOwner::User("example-user".to_string()).owner_type_str(),
            "User"
        );
        let project_json = serde_json::to_string(&project_target).unwrap();
        assert_eq!(
            serde_json::from_str::<BacklogTarget>(&project_json).unwrap(),
            project_target
        );

        assert_eq!(
            "merged".parse::<DependencySource>().unwrap(),
            DependencySource::Merged
        );
        assert_eq!(
            "table".parse::<DependencySource>().unwrap(),
            DependencySource::Table
        );
        assert_eq!(
            "native".parse::<DependencySource>().unwrap(),
            DependencySource::Native
        );
        assert!("invalid".parse::<DependencySource>().is_err());

        let refs = vec![
            PrerequisiteRef::LocalIssue(12),
            PrerequisiteRef::CrossRepoIssue {
                repo: "example-org/other-repo".to_string(),
                number: 99,
            },
            PrerequisiteRef::InaccessibleCrossRepo { count: 2 },
        ];
        assert_eq!(refs[0].to_string(), "#12");
        assert_eq!(refs[1].to_string(), "example-org/other-repo#99");
        assert_eq!(refs[2].to_string(), "inaccessible_cross_repo(2)");
        let refs_json = serde_json::to_string(&refs).unwrap();
        assert_eq!(
            serde_json::from_str::<Vec<PrerequisiteRef>>(&refs_json).unwrap(),
            refs
        );
    }

    #[test]
    fn evaluates_live_prerequisite_states_per_adr_0004() {
        assert_eq!(
            evaluate_live_prerequisite_state(&LiveIssueState::Closed {
                state_reason: Some(IssueStateReason::Completed)
            }),
            PrerequisiteStateEvaluation::Satisfied
        );
        assert_eq!(
            evaluate_live_prerequisite_state(&LiveIssueState::Closed { state_reason: None }),
            PrerequisiteStateEvaluation::Satisfied
        );
        assert_eq!(
            evaluate_live_prerequisite_state(&LiveIssueState::Open),
            PrerequisiteStateEvaluation::BlockedOpen
        );
        assert_eq!(
            evaluate_live_prerequisite_state(&LiveIssueState::Closed {
                state_reason: Some(IssueStateReason::NotPlanned)
            }),
            PrerequisiteStateEvaluation::BlockedAnomaly(
                PrerequisiteAnomalyReason::ClosedNotPlanned
            )
        );
        assert_eq!(
            evaluate_live_prerequisite_state(&LiveIssueState::Closed {
                state_reason: Some(IssueStateReason::Duplicate)
            }),
            PrerequisiteStateEvaluation::BlockedAnomaly(PrerequisiteAnomalyReason::ClosedDuplicate)
        );
        assert_eq!(
            evaluate_live_prerequisite_state(&LiveIssueState::Missing),
            PrerequisiteStateEvaluation::BlockedAnomaly(PrerequisiteAnomalyReason::MissingIssue)
        );
        assert_eq!(
            evaluate_live_prerequisite_state(&LiveIssueState::PullRequest),
            PrerequisiteStateEvaluation::BlockedAnomaly(PrerequisiteAnomalyReason::NotAnIssue)
        );
    }

    #[test]
    fn semantic_verification_and_precondition_checks_distinguish_benign_vs_superseded_edits() {
        let base = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 4 | #4 Story | `a` | `@agent-alpha` | In progress | None |
| 5 | #5 Added by human | `b` | | New | None |
";
        // Benign human edit adding row #5 still passes semantic verification for claim on #4!
        assert_eq!(
            verify_backlog_mutation(base, None, &BacklogMutation::claim(4, "Agent-Alpha")),
            VerificationOutcome::Verified
        );

        // Concurrent human edit overwrote #4 back to unclaimed -> fails verification, precondition CanRetry
        let overwritten = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 4 | #4 Story | `a` | | | None |
";
        assert!(matches!(
            verify_backlog_mutation(overwritten, None, &BacklogMutation::claim(4, "agent-alpha")),
            VerificationOutcome::Failed { .. }
        ));
        assert_eq!(
            check_conflict_retry_precondition(
                overwritten,
                None,
                &BacklogMutation::claim(4, "agent-alpha")
            ),
            ConflictPrecondition::CanRetry {
                prerequisites: vec![]
            }
        );

        // Human reassigned #4 to another owner -> HumanSuperseded
        let reassigned = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 4 | #4 Story | `a` | `@maintainer-carol` | Doing manually | None |
";
        assert!(matches!(
            check_conflict_retry_precondition(
                reassigned,
                None,
                &BacklogMutation::claim(4, "agent-alpha")
            ),
            ConflictPrecondition::HumanSuperseded { .. }
        ));
    }

    #[test]
    fn complete_unblocks_single_prerequisite_and_preserves_other_outcomes() {
        let body = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 19 | #19 Completed story | `agent` | `@agent-alpha` | PR #40 awaiting checks/review | None |
| 22 | #22 Single prereq | `agent` | | Blocked on prerequisites | #19 |
| 23 | #23 Mixed case prereq | `agent` | |   blocked ON prerequisites   | #19 |
| 24 | #24 Multi prereq | `agent` | | Blocked on prerequisites | #19, #20 |
| 25 | #25 Owned row | `agent` | `@agent-beta` | Blocked on prerequisites | #19 |
| 26 | #26 Needs human | `agent` | | Needs human | #19 |
| 27 | #27 Needs clarification | `agent` | | Needs clarification | #19 |
| 28 | #28 Pre-existing stale | `agent` | | Blocked on prerequisites | None |
";

        let patched = patch_backlog_body(body, None, &BacklogMutation::complete(19)).unwrap();
        assert!(patched.removed_target_row);
        assert_eq!(
            patched.updated_dependent_issues,
            vec![22, 23, 24, 25, 26, 27]
        );
        assert_eq!(patched.unblocked_dependent_issues, vec![22, 23]);
        assert_eq!(patched.reapplied_unblocked_issues, Vec::<u64>::new());
        assert!(!patched.body.contains("| 19 |"));

        // Single-prerequisite rows with empty owner and Blocked on prerequisites transition to Ready for implementation.
        assert!(patched.body.contains(
            "| 22 | #22 Single prereq | `agent` | | Ready for implementation | None |\n"
        ));
        assert!(patched.body.contains(
            "| 23 | #23 Mixed case prereq | `agent` | | Ready for implementation | None |\n"
        ));

        // Multi-prerequisite partial unblocking preserves Blocked on prerequisites.
        assert!(
            patched.body.contains(
                "| 24 | #24 Multi prereq | `agent` | | Blocked on prerequisites | #20 |\n"
            )
        );

        // Non-empty owner preserves Blocked on prerequisites.
        assert!(patched.body.contains(
            "| 25 | #25 Owned row | `agent` | `@agent-beta` | Blocked on prerequisites | None |\n"
        ));

        // Non-Blocked outcomes are preserved verbatim.
        assert!(
            patched
                .body
                .contains("| 26 | #26 Needs human | `agent` | | Needs human | None |\n")
        );
        assert!(patched.body.contains(
            "| 27 | #27 Needs clarification | `agent` | | Needs clarification | None |\n"
        ));

        // Unrelated pre-existing row is preserved untouched byte-for-byte.
        assert!(patched.body.contains(
            "| 28 | #28 Pre-existing stale | `agent` | | Blocked on prerequisites | None |\n"
        ));
    }

    #[test]
    fn patch_backlog_body_for_retry_reapplies_outcome_on_conflict_retry() {
        let partial_revert_body = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 22 | #22 Previously unblocked | `agent` | | Blocked on prerequisites | None |
| 23 | #23 Owned previously unblocked | `agent` | `@agent-beta` | Blocked on prerequisites | None |
| 24 | #24 Regained prereq | `agent` | | Blocked on prerequisites | #30 |
| 28 | #28 Unrelated stale | `agent` | | Blocked on prerequisites | None |
";
        let patched = patch_backlog_body_for_retry(
            partial_revert_body,
            None,
            &BacklogMutation::complete(19),
            &[22, 23, 24],
        )
        .unwrap();

        assert!(patched.changed);
        assert_eq!(patched.unblocked_dependent_issues, vec![22]);
        assert_eq!(patched.reapplied_unblocked_issues, vec![22]);
        assert!(patched.body.contains(
            "| 22 | #22 Previously unblocked | `agent` | | Ready for implementation | None |\n"
        ));
        assert!(patched.body.contains(
            "| 23 | #23 Owned previously unblocked | `agent` | `@agent-beta` | Blocked on prerequisites | None |\n"
        ));
        assert!(patched.body.contains(
            "| 24 | #24 Regained prereq | `agent` | | Blocked on prerequisites | #30 |\n"
        ));
        assert!(patched.body.contains(
            "| 28 | #28 Unrelated stale | `agent` | | Blocked on prerequisites | None |\n"
        ));
    }

    #[test]
    fn verify_complete_mutation_checks_unblocked_outcome() {
        let stale_unblocked = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 22 | #22 Dependent | `agent` | | Blocked on prerequisites | None |
";
        // Passing an empty unblocked-row list skips the Outcome check so unrelated pre-existing
        // stale rows do not cause false failures.
        assert_eq!(
            verify_complete_mutation(stale_unblocked, None, 19, &[]),
            VerificationOutcome::Verified
        );
        assert!(matches!(
            verify_complete_mutation(stale_unblocked, None, 19, &[22]),
            VerificationOutcome::Failed { .. }
        ));

        let stale_mixed_case = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 22 | #22 Dependent | `agent` | |   blocked ON prerequisites   | None |
";
        assert!(matches!(
            verify_complete_mutation(stale_mixed_case, None, 19, &[22]),
            VerificationOutcome::Failed { .. }
        ));

        let verified_body = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 22 | #22 Ready | `agent` | | Ready for implementation | None |
| 24 | #24 Partial | `agent` | | Blocked on prerequisites | #20 |
| 25 | #25 Owned | `agent` | `@agent-beta` | Blocked on prerequisites | None |
| 26 | #26 Human | `agent` | | Needs human | None |
";
        assert_eq!(
            verify_complete_mutation(verified_body, None, 19, &[22, 24, 25, 26]),
            VerificationOutcome::Verified
        );

        // Scoped verification ignores unrelated pre-existing stale rows while catching unblocked ones.
        let with_unrelated_stale = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 22 | #22 Ready | `agent` | | Ready for implementation | None |
| 28 | #28 Pre-existing stale | `agent` | | Blocked on prerequisites | None |
";
        assert_eq!(
            verify_complete_mutation(with_unrelated_stale, None, 19, &[22]),
            VerificationOutcome::Verified
        );
        assert!(matches!(
            verify_complete_mutation(with_unrelated_stale, None, 19, &[22, 28]),
            VerificationOutcome::Failed { .. }
        ));
    }

    #[test]
    fn claim_precondition_rejects_different_owner_keeps_same_actor_idempotent_and_ignores_outcome()
    {
        let body = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 45 | #45 Already claimed | `agent` | `@agent-beatriz[bot]` | In progress | None |
| 46 | #46 Human unblocked | `agent` | | Needs clarification | None |
";
        // Different actor is rejected without mutating.
        assert_eq!(
            patch_backlog_body(
                body,
                None,
                &BacklogMutation::claim(45, "agent-alejandro[bot]")
            ),
            Err(BacklogPatchError::AlreadyClaimed {
                issue_number: 45,
                current_owner: "agent-beatriz[bot]".to_string(),
            })
        );

        // Same actor (case-insensitive) remains an idempotent no-op, even when CONWIP is at cap.
        let same_actor = patch_backlog_body_with_conwip(
            body,
            None,
            &BacklogMutation::claim(45, "Agent-Beatriz[bot]"),
            Some(ClaimConwipLimit {
                max_active_backlog_items: 1,
                extra_pr_only_count: 0,
            }),
        )
        .unwrap();
        assert!(same_actor.body.contains("`@Agent-Beatriz[bot]`") || !same_actor.changed);

        let exact_same = patch_backlog_body_with_conwip(
            body,
            None,
            &BacklogMutation::claim(45, "agent-beatriz[bot]"),
            Some(ClaimConwipLimit {
                max_active_backlog_items: 1,
                extra_pr_only_count: 0,
            }),
        )
        .unwrap();
        assert!(!exact_same.changed);
        assert_eq!(exact_same.body, body);

        // Unowned row with Outcome prose "Needs clarification" stays claimable (Outcome never parsed).
        let unblocked = patch_backlog_body(
            body,
            None,
            &BacklogMutation::claim(46, "agent-alejandro[bot]"),
        )
        .unwrap();
        assert!(unblocked.changed);
        assert!(unblocked.body.contains(
            "| 46 | #46 Human unblocked | `agent` | `@agent-alejandro[bot]` | In progress | None |"
        ));
    }

    #[test]
    fn claim_precondition_enforces_conwip_cap_including_extra_pr_count_and_conflict_retry() {
        let body = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 45 | #45 Active | `agent` | `@agent-beatriz[bot]` | In progress | None |
| 46 | #46 Next | `agent` | | Ready for implementation | None |
";
        // 1 active row + 1 extra PR-only item == cap 2 -> rejected.
        assert_eq!(
            patch_backlog_body_with_conwip(
                body,
                None,
                &BacklogMutation::claim(46, "agent-alejandro[bot]"),
                Some(ClaimConwipLimit {
                    max_active_backlog_items: 2,
                    extra_pr_only_count: 1,
                }),
            ),
            Err(BacklogPatchError::ConwipCapReached { active: 2, max: 2 })
        );

        // Same check on conflict-retry path.
        assert_eq!(
            check_conflict_retry_precondition_with_conwip(
                body,
                None,
                &BacklogMutation::claim(46, "agent-alejandro[bot]"),
                Some(ClaimConwipLimit {
                    max_active_backlog_items: 2,
                    extra_pr_only_count: 1,
                }),
            ),
            ConflictPrecondition::ConwipCapReached { active: 2, max: 2 }
        );

        // Below cap (1 active + 0 extra < 2) -> allowed.
        let allowed = patch_backlog_body_with_conwip(
            body,
            None,
            &BacklogMutation::claim(46, "agent-alejandro[bot]"),
            Some(ClaimConwipLimit {
                max_active_backlog_items: 2,
                extra_pr_only_count: 0,
            }),
        )
        .unwrap();
        assert!(allowed.changed);
    }

    #[test]
    fn release_and_update_outcome_enforce_owner_fencing() {
        let body = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 45 | #45 Owned by Beatriz | `agent` | `@agent-beatriz[bot]` | In progress | None |
| 46 | #46 Unowned | `agent` | | Ready | None |
";
        // Different agent cannot Release or UpdateOutcome on Beatriz's row.
        assert_eq!(
            patch_backlog_body(
                body,
                None,
                &BacklogMutation::escalate_needs_human(45, "agent-alejandro[bot]"),
            ),
            Err(BacklogPatchError::NotOwnedByAgent {
                issue_number: 45,
                agent: "agent-alejandro[bot]".to_string(),
                current_owner: Some("agent-beatriz[bot]".to_string()),
            })
        );
        assert_eq!(
            patch_backlog_body(
                body,
                None,
                &BacklogMutation::pr_opened(45, "agent-alejandro[bot]", 99),
            ),
            Err(BacklogPatchError::NotOwnedByAgent {
                issue_number: 45,
                agent: "agent-alejandro[bot]".to_string(),
                current_owner: Some("agent-beatriz[bot]".to_string()),
            })
        );

        // Unowned row cannot be released or updated either.
        assert_eq!(
            patch_backlog_body(
                body,
                None,
                &BacklogMutation::escalate_needs_human(46, "agent-alejandro[bot]"),
            ),
            Err(BacklogPatchError::NotOwnedByAgent {
                issue_number: 46,
                agent: "agent-alejandro[bot]".to_string(),
                current_owner: None,
            })
        );

        // Owning agent succeeds (case-insensitive).
        let updated = patch_backlog_body(
            body,
            None,
            &BacklogMutation::pr_opened(45, "Agent-Beatriz[bot]", 99),
        )
        .unwrap();
        assert!(updated.body.contains("PR #99 awaiting checks/review"));

        let released = patch_backlog_body(
            &updated.body,
            None,
            &BacklogMutation::escalate_needs_human(45, "agent-beatriz[bot]"),
        )
        .unwrap();
        assert!(
            released
                .body
                .contains("| 45 | #45 Owned by Beatriz | `agent` | | Needs human | None |")
        );
    }

    #[test]
    fn complete_merged_mode_withholds_unblocking_when_native_blockers_remain() {
        let body = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 19 | #19 Completed story | `backlog` | `@agent-alpha` | In progress | None |
| 22 | #22 Still blocked natively | `backlog` | | Blocked on prerequisites | #19 |
| 23 | #23 Fully unblocked | `backlog` | | Blocked on prerequisites | #19 |
";
        let options = CompletePatchOptions {
            dependency_source: DependencySource::Merged,
            native_still_blocked_issues: BTreeSet::from([22]),
        };

        let patched = patch_backlog_body_with_complete_options(
            body,
            Some("example-org/example-repo"),
            &BacklogMutation::complete(19),
            &[],
            None,
            &options,
        )
        .unwrap();

        assert!(patched.removed_target_row);
        assert_eq!(patched.updated_dependent_issues, vec![22, 23]);
        assert_eq!(patched.unblocked_dependent_issues, vec![23]);
        assert!(patched.body.contains(
            "| 22 | #22 Still blocked natively | `backlog` | | Blocked on prerequisites | None |"
        ));
        assert!(patched.body.contains(
            "| 23 | #23 Fully unblocked | `backlog` | | Ready for implementation | None |"
        ));
        assert_eq!(
            verify_complete_mutation_with_source(
                &patched.body,
                Some("example-org/example-repo"),
                19,
                &patched.unblocked_dependent_issues,
                DependencySource::Merged,
            ),
            VerificationOutcome::Verified
        );
    }

    #[test]
    fn complete_native_mode_removes_row_without_rewriting_markdown_prerequisites() {
        let body = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 19 | #19 Completed story | `backlog` | `@agent-alpha` | In progress | None |
| 22 | #22 Dependent story | `backlog` | | Blocked on prerequisites | #19 |
";
        let options = CompletePatchOptions {
            dependency_source: DependencySource::Native,
            native_still_blocked_issues: BTreeSet::new(),
        };

        let patched = patch_backlog_body_with_complete_options(
            body,
            Some("example-org/example-repo"),
            &BacklogMutation::complete(19),
            &[],
            None,
            &options,
        )
        .unwrap();

        assert!(patched.removed_target_row);
        assert_eq!(patched.updated_dependent_issues, Vec::<u64>::new());
        assert_eq!(patched.unblocked_dependent_issues, Vec::<u64>::new());
        assert!(patched.body.contains(
            "| 22 | #22 Dependent story | `backlog` | | Blocked on prerequisites | #19 |"
        ));
        assert_eq!(
            verify_complete_mutation_with_source(
                &patched.body,
                Some("example-org/example-repo"),
                19,
                &[],
                DependencySource::Native,
            ),
            VerificationOutcome::Verified
        );
        assert!(matches!(
            verify_complete_mutation_with_source(
                &patched.body,
                Some("example-org/example-repo"),
                19,
                &[],
                DependencySource::Table,
            ),
            VerificationOutcome::Failed { .. }
        ));
    }
}
