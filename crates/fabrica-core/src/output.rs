use crate::convergence::{DiffLineMap, ReviewTarget};
pub use crate::decomposition::{DecompositionCritiqueOutput, DecompositionOutput};
use crate::prompt::{OUTPUT_END_SENTINEL, OUTPUT_START_SENTINEL};
use crate::stage::{ReasoningStage, ReasoningStage::Delivery, Stage};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

pub const OUTPUT_SCHEMA_VERSION: u32 = 1;
pub const MAX_SUMMARY_CHARS: usize = 500;
pub const MAX_FOLLOWUP_PROPOSALS: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExtractionSource {
    Sentinels,
    TrailingJsonFallback,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StageOutputError {
    #[error("no structured stage output found in assistant response")]
    MissingOutput,

    #[error("failed to parse stage output JSON: {message}")]
    InvalidJson { message: String },

    #[error("stage output failed schema/semantic validation: {errors:?}")]
    ValidationFailed { errors: Vec<String> },
}

impl StageOutputError {
    /// Returns human- and model-readable error lines suitable for the repair pass prompt.
    pub fn error_messages(&self) -> Vec<String> {
        match self {
            Self::MissingOutput => vec![
                "Missing JSON payload delimited by <!-- fabrica:output:start --> and <!-- fabrica:output:end -->.".to_string(),
            ],
            Self::InvalidJson { message } => vec![format!("Invalid JSON payload: {message}")],
            Self::ValidationFailed { errors } => errors.clone(),
        }
    }
}

/// Optional contextual data needed for cross-field validation (e.g., Stage 5a unresolved thread IDs).
#[derive(Debug, Clone, Default)]
pub struct OutputValidationContext {
    pub review: Option<ReviewVerificationScope>,
    pub expected_unresolved_thread_ids: Vec<String>,
    pub decomposition: Option<crate::decomposition::DecompositionRequest>,
    pub critique_targets: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedStageOutput {
    pub output: StageOutput,
    pub source: ExtractionSource,
    pub test_declarations: crate::test_validity::Declarations,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum StageOutput {
    Readiness(ReadinessOutput),
    Implementation(ImplementationOutput),
    Review(ReviewOutput),
    Feedback(FeedbackOutput),
    CiFix(CiFixOutput),
    ConflictResolution(ConflictResolutionOutput),
    Followup(FollowupOutput),
    Decomposition(DecompositionOutput),
    DecompositionCritique(DecompositionCritiqueOutput),
}

impl StageOutput {
    pub const fn stage(&self) -> ReasoningStage {
        match self {
            Self::Readiness(_) => Delivery(Stage::Readiness),
            Self::Implementation(_) => Delivery(Stage::Implementation),
            Self::Review(_) => Delivery(Stage::Review),
            Self::Feedback(_) => Delivery(Stage::Feedback),
            Self::CiFix(_) => Delivery(Stage::CiFix),
            Self::ConflictResolution(_) => Delivery(Stage::ConflictResolution),
            Self::Followup(_) => Delivery(Stage::Followup),
            Self::Decomposition(_) => ReasoningStage::Decomposition,
            Self::DecompositionCritique(_) => ReasoningStage::DecompositionCritique,
        }
    }

    pub fn summary(&self) -> &str {
        match self {
            Self::Readiness(o) => &o.summary,
            Self::Implementation(o) => &o.summary,
            Self::Review(o) => &o.summary,
            Self::Feedback(o) => &o.summary,
            Self::CiFix(o) => &o.summary,
            Self::ConflictResolution(o) => &o.summary,
            Self::Followup(o) => &o.summary,
            Self::Decomposition(o) => &o.summary,
            Self::DecompositionCritique(o) => &o.summary,
        }
    }
}

// ---------- Stage 2: readiness ----------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadinessVerdict {
    Ready,
    NeedsClarification,
    AlreadyResolved,
    TooComplex,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadinessQuestion {
    pub id: String,
    pub topic: String,
    pub question: String,
    #[serde(default)]
    pub file_refs: Vec<String>,
    #[serde(default)]
    pub suggested_default: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolutionEvidence {
    pub criterion: String,
    pub evidence: String,
    #[serde(default)]
    pub refs: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadinessOutput {
    pub schema_version: u32,
    pub stage: Stage,
    pub summary: String,
    pub verdict: ReadinessVerdict,
    #[serde(default)]
    pub questions: Vec<ReadinessQuestion>,
    #[serde(default)]
    pub resolution_evidence: Vec<ResolutionEvidence>,
    #[serde(default)]
    pub complexity_rationale: Option<String>,
    #[serde(default)]
    pub suggested_subtasks: Vec<String>,
    #[serde(default)]
    pub acceptance_criteria_checked: Vec<String>,
    #[serde(default)]
    pub assumptions: Vec<String>,
}

// ---------- Stage 3: implementation ----------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImplementationStatus {
    Completed,
    Blocked,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestRunRecord {
    pub command: String,
    pub passed: bool,
    #[serde(default)]
    pub notes: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImplementationOutput {
    pub schema_version: u32,
    pub stage: Stage,
    pub summary: String,
    pub status: ImplementationStatus,
    #[serde(default)]
    pub commit_summary: Option<String>,
    #[serde(default)]
    pub pr_title: Option<String>,
    #[serde(default)]
    pub pr_summary_bullets: Vec<String>,
    #[serde(default)]
    pub tests_run: Vec<TestRunRecord>,
    #[serde(default)]
    pub blocking_reason: Option<String>,
}

// ---------- Stage 4: review ----------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewVerdict {
    Approve,
    RequestChanges,
}

impl ReviewVerdict {
    /// Canonical lowercase string matching serde serialization and `review.submitted` telemetry.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Approve => "approve",
            Self::RequestChanges => "request_changes",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FindingSeverity {
    Blocking,
    NonBlocking,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum DiffSide {
    #[default]
    Right,
    Left,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewFinding {
    pub severity: FindingSeverity,
    pub path: String,
    pub line: u32,
    #[serde(default)]
    pub end_line: Option<u32>,
    #[serde(default)]
    pub side: DiffSide,
    pub comment: String,
    #[serde(default)]
    pub suggestion: Option<String>,
    #[serde(default)]
    pub suggested_code: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewOutput {
    pub schema_version: u32,
    pub stage: Stage,
    pub summary: String,
    pub verdict: ReviewVerdict,
    pub review_body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification: Option<Box<ReviewVerification>>,
    #[serde(default)]
    pub findings: Vec<ReviewFinding>,
}

#[derive(Debug, Clone)]
pub struct ReviewVerificationScope {
    pub repo: String,
    pub pr_number: u64,
    pub head_sha: String,
    pub targets: Vec<ReviewTarget>,
    pub diff: DiffLineMap,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewVerification {
    pub repo: String,
    pub pr_number: u64,
    pub head_sha: String,
    pub items: Vec<FindingVerification>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerificationOutcome {
    Addressed,
    Unresolved,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FindingVerification {
    pub review_id: u64,
    pub finding_id: String,
    pub outcome: VerificationOutcome,
    pub path: String,
    pub line: u32,
    pub side: DiffSide,
    pub explanation: String,
    pub regression_check: String,
    pub blocking_finding_index: Option<usize>,
}

impl ReviewOutput {
    pub fn validate_verification(
        &self,
        scope: Option<&ReviewVerificationScope>,
    ) -> Result<(), &'static str> {
        let (scope, verification) = match (scope, self.verification.as_deref()) {
            (None, None) => return Ok(()),
            (Some(scope), Some(verification)) => (scope, verification),
            (Some(_), None) => return Err("Missing required prior finding verification."),
            (None, Some(_)) => return Err("Unexpected prior finding verification."),
        };
        if verification.repo != scope.repo
            || verification.pr_number != scope.pr_number
            || verification.head_sha != scope.head_sha
            || scope.targets.is_empty()
        {
            return Err("Verification must match the repository, PR and exact current head.");
        }
        let mut remaining: BTreeSet<_> = scope
            .targets
            .iter()
            .map(|t| (t.review_id, t.finding_id.as_str()))
            .collect();
        let mut explanations = BTreeSet::new();
        for item in &verification.items {
            if !remaining.remove(&(item.review_id, item.finding_id.as_str())) {
                return Err("Duplicate or unexpected review/finding pair.");
            }
            if item.line == 0
                || !scope.diff.contains_line(&item.path, item.side, item.line)
                || item.explanation.split_whitespace().count() < 5
                || item.regression_check.split_whitespace().count() < 5
                || item.explanation.trim() == item.regression_check.trim()
                || !explanations.insert(item.explanation.trim())
            {
                return Err(
                    "Each verification needs a diff location, distinct explanation and regression check.",
                );
            }
            match (item.outcome, item.blocking_finding_index) {
                (VerificationOutcome::Addressed, None) => {}
                (VerificationOutcome::Unresolved, Some(index))
                    if self.verdict == ReviewVerdict::RequestChanges
                        && self.findings.get(index).is_some_and(|f| {
                            f.severity == FindingSeverity::Blocking
                                && f.path == item.path
                                && f.side == item.side
                                && (f.line..=f.end_line.unwrap_or(f.line)).contains(&item.line)
                        }) => {}
                _ => {
                    return Err(
                        "Each unresolved item must reference a blocking finding and request changes; addressed items cannot reference blockers.",
                    );
                }
            }
        }
        if !remaining.is_empty() {
            return Err("Verification must cover every prior review/finding pair.");
        }
        Ok(())
    }
}

// ---------- Stage 5a: feedback ----------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FeedbackStatus {
    Addressed,
    Blocked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DispositionAction {
    Implemented,
    Declined,
    Deferred,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeedbackDisposition {
    pub thread_id: String,
    pub action: DispositionAction,
    pub rationale: String,
    #[serde(default)]
    pub commit_sha: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeedbackOutput {
    pub schema_version: u32,
    pub stage: Stage,
    pub summary: String,
    pub status: FeedbackStatus,
    #[serde(default)]
    pub dispositions: Vec<FeedbackDisposition>,
    #[serde(default)]
    pub commits_created: bool,
    #[serde(default)]
    pub pr_title: Option<String>,
    #[serde(default)]
    pub pr_summary_bullets: Option<Vec<String>>,
    #[serde(default)]
    pub blocking_reason: Option<String>,
}

// ---------- Stage 5b: ci_fix ----------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CiFixStatus {
    Fixed,
    TransientFlake,
    Unfixable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CiFixOutput {
    pub schema_version: u32,
    pub stage: Stage,
    pub summary: String,
    pub status: CiFixStatus,
    #[serde(default)]
    pub root_cause: Option<String>,
    #[serde(default)]
    pub failing_checks: Vec<String>,
    #[serde(default)]
    pub changes_summary: Option<String>,
    #[serde(default)]
    pub tests_run: Vec<TestRunRecord>,
    #[serde(default)]
    pub blocking_reason: Option<String>,
}

// ---------- Stage 5c: conflict_resolution ----------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictResolutionStatus {
    Resolved,
    Unresolvable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedFile {
    pub path: String,
    pub resolution_summary: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConflictResolutionOutput {
    pub schema_version: u32,
    pub stage: Stage,
    pub summary: String,
    pub status: ConflictResolutionStatus,
    #[serde(default)]
    pub resolved_files: Vec<ResolvedFile>,
    #[serde(default)]
    pub tests_run: Vec<TestRunRecord>,
    #[serde(default)]
    pub pr_title: Option<String>,
    #[serde(default)]
    pub pr_summary_bullets: Option<Vec<String>>,
    #[serde(default)]
    pub blocking_reason: Option<String>,
}

// ---------- Stage 7: followup ----------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FollowupCategory {
    Feature,
    Bug,
    TechDebt,
    Conventions,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpenWorkCheck {
    Distinct,
    Covered,
    #[default]
    Unverified,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FollowupProposal {
    #[serde(default)]
    pub open_work_check: OpenWorkCheck,
    pub category: FollowupCategory,
    pub title: String,
    pub rationale: String,
    #[serde(default)]
    pub subsystems: Vec<String>,
    pub body_markdown: String,
    #[serde(default)]
    pub source_refs: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FollowupOutput {
    pub schema_version: u32,
    pub stage: Stage,
    pub summary: String,
    #[serde(default)]
    pub proposals: Vec<FollowupProposal>,
}

impl DecompositionOutput {
    pub fn validate_output(
        &self,
        request: Option<&crate::decomposition::DecompositionRequest>,
    ) -> Result<(), StageOutputError> {
        let mut errors = Vec::new();
        validate_common_envelope(
            self.schema_version,
            self.stage,
            ReasoningStage::Decomposition,
            &self.summary,
            &mut errors,
        );
        if let Err(error) = self.validate(request) {
            errors.push(error);
        }
        finish_validation(errors)
    }
}

impl DecompositionCritiqueOutput {
    pub fn validate_output(&self, targets: &BTreeSet<String>) -> Result<(), StageOutputError> {
        let mut errors = Vec::new();
        validate_common_envelope(
            self.schema_version,
            self.stage,
            ReasoningStage::DecompositionCritique,
            &self.summary,
            &mut errors,
        );
        if let Err(error) = self.validate(targets) {
            errors.push(error);
        }
        finish_validation(errors)
    }
}

/// Extracts and validates a structured stage JSON output from an assistant message per ADR 0003.
pub fn parse_and_validate_stage_output(
    expected_stage: impl Into<ReasoningStage>,
    assistant_message: &str,
    ctx: &OutputValidationContext,
) -> Result<ParsedStageOutput, StageOutputError> {
    let expected_stage = expected_stage.into();
    let (json_payload, source) = extract_json_payload(expected_stage, assistant_message)?;

    let output = match expected_stage {
        ReasoningStage::Decomposition => {
            let parsed: DecompositionOutput = parse_json(&json_payload)?;
            parsed.validate_output(ctx.decomposition.as_ref())?;
            StageOutput::Decomposition(parsed)
        }
        ReasoningStage::DecompositionCritique => {
            let parsed: DecompositionCritiqueOutput = parse_json(&json_payload)?;
            parsed.validate_output(&ctx.critique_targets)?;
            StageOutput::DecompositionCritique(parsed)
        }
        Delivery(Stage::Readiness) => {
            let parsed: ReadinessOutput = parse_json(&json_payload)?;
            validate_readiness(&parsed)?;
            StageOutput::Readiness(parsed)
        }
        Delivery(Stage::Implementation) => {
            let parsed: ImplementationOutput = parse_json(&json_payload)?;
            validate_implementation(&parsed)?;
            StageOutput::Implementation(parsed)
        }
        Delivery(Stage::Review) => {
            let parsed: ReviewOutput = parse_json(&json_payload)?;
            validate_review(&parsed)?;
            parsed
                .validate_verification(ctx.review.as_ref())
                .map_err(|error| StageOutputError::ValidationFailed {
                    errors: vec![error.into()],
                })?;
            StageOutput::Review(parsed)
        }
        Delivery(Stage::Feedback) => {
            let parsed: FeedbackOutput = parse_json(&json_payload)?;
            validate_feedback(&parsed, ctx)?;
            StageOutput::Feedback(parsed)
        }
        Delivery(Stage::CiFix) => {
            let parsed: CiFixOutput = parse_json(&json_payload)?;
            validate_ci_fix(&parsed)?;
            StageOutput::CiFix(parsed)
        }
        Delivery(Stage::ConflictResolution) => {
            let parsed: ConflictResolutionOutput = parse_json(&json_payload)?;
            validate_conflict_resolution(&parsed)?;
            StageOutput::ConflictResolution(parsed)
        }
        Delivery(Stage::Followup) => {
            let parsed: FollowupOutput = parse_json(&json_payload)?;
            validate_followup(&parsed)?;
            StageOutput::Followup(parsed)
        }
    };

    // Advisory metadata must not turn an otherwise valid stage into a model retry.
    let test_declarations = match expected_stage {
        Delivery(
            Stage::Readiness
            | Stage::Implementation
            | Stage::Feedback
            | Stage::CiFix
            | Stage::ConflictResolution,
        ) => serde_json::from_str(&json_payload).unwrap_or_else(|_| {
            crate::test_validity::Declarations {
                invalid: true,
                ..Default::default()
            }
        }),
        _ => crate::test_validity::Declarations::default(),
    };
    Ok(ParsedStageOutput {
        output,
        source,
        test_declarations,
    })
}

fn parse_json<T: for<'de> Deserialize<'de>>(raw: &str) -> Result<T, StageOutputError> {
    serde_json::from_str(raw).map_err(|e| StageOutputError::InvalidJson {
        message: e.to_string(),
    })
}

/// Extracts the last `<!-- fabrica:output:start --> ... <!-- fabrica:output:end -->` block,
/// or falls back narrowly to a trailing fenced ` ```json ` block whose `schema_version` and
/// `stage` match `expected_stage`.
fn extract_json_payload(
    expected_stage: ReasoningStage,
    text: &str,
) -> Result<(String, ExtractionSource), StageOutputError> {
    if let Some(inner) = extract_last_sentinel_block(text) {
        return Ok((
            strip_optional_json_fence(inner),
            ExtractionSource::Sentinels,
        ));
    }

    if let Some(fenced) = extract_trailing_json_fence(text) {
        // Narrow fallback: only accept when schema_version == 1 and stage matches expected_stage.
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&fenced) {
            let ver_ok = val
                .get("schema_version")
                .and_then(serde_json::Value::as_u64)
                == Some(u64::from(OUTPUT_SCHEMA_VERSION));
            let stage_ok = val.get("stage").and_then(serde_json::Value::as_str)
                == Some(expected_stage.as_str());
            if ver_ok && stage_ok {
                return Ok((fenced, ExtractionSource::TrailingJsonFallback));
            }
        }
    }

    Err(StageOutputError::MissingOutput)
}

fn extract_last_sentinel_block(text: &str) -> Option<&str> {
    let mut best: Option<&str> = None;
    let mut search_from = 0usize;

    while let Some(rel_start) = text[search_from..].find(OUTPUT_START_SENTINEL) {
        let content_start = search_from + rel_start + OUTPUT_START_SENTINEL.len();
        if let Some(rel_end) = text[content_start..].find(OUTPUT_END_SENTINEL) {
            let content_end = content_start + rel_end;
            best = Some(text[content_start..content_end].trim());
            search_from = content_end + OUTPUT_END_SENTINEL.len();
        } else {
            break;
        }
    }
    best
}

fn strip_optional_json_fence(raw: &str) -> String {
    let trimmed = raw.trim();
    if !trimmed.starts_with("```") {
        return trimmed.to_string();
    }
    let mut lines = trimmed.lines();
    let Some(first) = lines.next() else {
        return trimmed.to_string();
    };
    let fence_header = first.trim();
    if !fence_header.starts_with("```") {
        return trimmed.to_string();
    }
    let body_lines: Vec<&str> = lines.collect();
    if let Some(last) = body_lines.last()
        && last.trim().starts_with("```")
        && last.trim().chars().all(|c| c == '`')
    {
        return body_lines[..body_lines.len() - 1]
            .join("\n")
            .trim()
            .to_string();
    }
    trimmed.to_string()
}

fn extract_trailing_json_fence(text: &str) -> Option<String> {
    let trimmed = text.trim_end();
    if !trimmed.ends_with("```") {
        return None;
    }
    let lines: Vec<&str> = trimmed.lines().collect();
    let last_line = lines.last()?.trim();
    if last_line != "```" {
        return None;
    }

    for idx in (0..lines.len().saturating_sub(1)).rev() {
        let line = lines[idx].trim();
        if line.starts_with("```") {
            let lang = line.trim_start_matches('`').trim();
            if lang.eq_ignore_ascii_case("json") {
                return Some(
                    lines[idx + 1..lines.len() - 1]
                        .join("\n")
                        .trim()
                        .to_string(),
                );
            }
            return None;
        }
    }
    None
}

fn validate_common_envelope(
    schema_version: u32,
    stage: impl Into<ReasoningStage>,
    expected_stage: impl Into<ReasoningStage>,
    summary: &str,
    errors: &mut Vec<String>,
) {
    let (stage, expected_stage) = (stage.into(), expected_stage.into());
    if schema_version != OUTPUT_SCHEMA_VERSION {
        errors.push(format!(
            "schema_version must be {OUTPUT_SCHEMA_VERSION}, got {schema_version}"
        ));
    }
    if stage != expected_stage {
        errors.push(format!(
            "stage must be '{}', got '{}'",
            expected_stage.as_str(),
            stage.as_str()
        ));
    }
    let trimmed = summary.trim();
    if trimmed.is_empty() {
        errors.push("summary must be a non-empty string".to_string());
    } else if trimmed.chars().count() > MAX_SUMMARY_CHARS {
        errors.push(format!(
            "summary exceeds maximum length of {MAX_SUMMARY_CHARS} characters"
        ));
    }
}

fn finish_validation(errors: Vec<String>) -> Result<(), StageOutputError> {
    if errors.is_empty() {
        Ok(())
    } else {
        Err(StageOutputError::ValidationFailed { errors })
    }
}

pub fn validate_readiness(out: &ReadinessOutput) -> Result<(), StageOutputError> {
    let mut errors = Vec::new();
    validate_common_envelope(
        out.schema_version,
        out.stage,
        Stage::Readiness,
        &out.summary,
        &mut errors,
    );

    match out.verdict {
        ReadinessVerdict::Ready => {
            if !out.questions.is_empty() {
                errors.push("verdict 'ready' requires 'questions' to be empty".to_string());
            }
            if !out.resolution_evidence.is_empty() {
                errors
                    .push("verdict 'ready' requires 'resolution_evidence' to be empty".to_string());
            }
            if out
                .complexity_rationale
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
            {
                errors
                    .push("verdict 'ready' requires 'complexity_rationale' to be null".to_string());
            }
        }
        ReadinessVerdict::NeedsClarification => {
            if out.questions.is_empty() {
                errors.push(
                    "verdict 'needs_clarification' requires at least one item in 'questions'"
                        .to_string(),
                );
            }
            for (idx, q) in out.questions.iter().enumerate() {
                if q.question.trim().is_empty() {
                    errors.push(format!("questions[{idx}].question must be non-empty"));
                }
            }
        }
        ReadinessVerdict::AlreadyResolved => {
            if out.resolution_evidence.is_empty() {
                errors.push(
                    "verdict 'already_resolved' requires at least one item in 'resolution_evidence'"
                        .to_string(),
                );
            }
            for (idx, ev) in out.resolution_evidence.iter().enumerate() {
                if ev.evidence.trim().is_empty() {
                    errors.push(format!(
                        "resolution_evidence[{idx}].evidence must be non-empty"
                    ));
                }
            }
        }
        ReadinessVerdict::TooComplex => {
            if out
                .complexity_rationale
                .as_deref()
                .is_none_or(|s| s.trim().is_empty())
            {
                errors.push(
                    "verdict 'too_complex' requires a non-empty 'complexity_rationale'".to_string(),
                );
            }
        }
    }

    finish_validation(errors)
}

fn validate_implementation(out: &ImplementationOutput) -> Result<(), StageOutputError> {
    let mut errors = Vec::new();
    validate_common_envelope(
        out.schema_version,
        out.stage,
        Stage::Implementation,
        &out.summary,
        &mut errors,
    );

    if out.status == ImplementationStatus::Blocked
        && out
            .blocking_reason
            .as_deref()
            .is_none_or(|s| s.trim().is_empty())
    {
        errors.push("status 'blocked' requires a non-empty 'blocking_reason'".to_string());
    }

    finish_validation(errors)
}

fn validate_review(out: &ReviewOutput) -> Result<(), StageOutputError> {
    let mut errors = Vec::new();
    validate_common_envelope(
        out.schema_version,
        out.stage,
        Stage::Review,
        &out.summary,
        &mut errors,
    );

    if out.review_body.trim().is_empty() {
        errors.push("review_body must be non-empty".to_string());
    }

    let blocking_count = out
        .findings
        .iter()
        .filter(|f| f.severity == FindingSeverity::Blocking)
        .count();

    match out.verdict {
        ReviewVerdict::Approve if blocking_count > 0 => {
            errors.push(format!(
                "verdict 'approve' requires 0 blocking findings, found {blocking_count}"
            ));
        }
        ReviewVerdict::RequestChanges if blocking_count == 0 => {
            errors.push(
                "verdict 'request_changes' requires at least one finding with severity 'blocking'"
                    .to_string(),
            );
        }
        _ => {}
    }

    for (idx, finding) in out.findings.iter().enumerate() {
        if finding.path.trim().is_empty() {
            errors.push(format!("findings[{idx}].path must be non-empty"));
        }
        if finding.line == 0 {
            errors.push(format!("findings[{idx}].line must be >= 1"));
        }
        if let Some(end_line) = finding.end_line
            && end_line < finding.line
        {
            errors.push(format!(
                "findings[{idx}].end_line ({end_line}) cannot be less than line ({})",
                finding.line
            ));
        }
        if finding.comment.trim().is_empty() {
            errors.push(format!("findings[{idx}].comment must be non-empty"));
        }
        if finding
            .suggested_code
            .as_ref()
            .is_some_and(|code| code.contains('\0'))
        {
            errors.push(format!(
                "findings[{idx}].suggested_code must not contain NUL bytes"
            ));
        }
    }

    finish_validation(errors)
}

fn validate_feedback(
    out: &FeedbackOutput,
    ctx: &OutputValidationContext,
) -> Result<(), StageOutputError> {
    let mut errors = Vec::new();
    validate_common_envelope(
        out.schema_version,
        out.stage,
        Stage::Feedback,
        &out.summary,
        &mut errors,
    );

    match out.status {
        FeedbackStatus::Blocked => {
            if out
                .blocking_reason
                .as_deref()
                .is_none_or(|s| s.trim().is_empty())
            {
                errors.push("status 'blocked' requires a non-empty 'blocking_reason'".to_string());
            }
        }
        FeedbackStatus::Addressed => {
            let expected: BTreeSet<_> = ctx
                .expected_unresolved_thread_ids
                .iter()
                .map(String::as_str)
                .collect();
            let mut seen = BTreeSet::new();
            for (idx, d) in out.dispositions.iter().enumerate() {
                let id = d.thread_id.as_str();
                if id.trim().is_empty() {
                    errors.push(format!("dispositions[{idx}].thread_id must be non-empty"));
                } else if !seen.insert(id) {
                    errors.push(format!("dispositions[{idx}].thread_id is a duplicate"));
                } else if !expected.contains(id) {
                    errors.push(format!("dispositions[{idx}].thread_id is not actionable"));
                }
                if d.rationale.trim().is_empty() {
                    errors.push(format!("dispositions[{idx}].rationale must be non-empty"));
                }
            }
            for expected_id in expected.difference(&seen) {
                errors.push(format!(
                    "status 'addressed' is missing a disposition for unresolved thread '{expected_id}'"
                ));
            }
        }
    }

    finish_validation(errors)
}

fn validate_ci_fix(out: &CiFixOutput) -> Result<(), StageOutputError> {
    let mut errors = Vec::new();
    validate_common_envelope(
        out.schema_version,
        out.stage,
        Stage::CiFix,
        &out.summary,
        &mut errors,
    );

    if out.status == CiFixStatus::TransientFlake
        && out
            .root_cause
            .as_deref()
            .is_none_or(|s| s.trim().is_empty())
    {
        errors.push("status 'transient_flake' requires a non-empty 'root_cause'".to_string());
    }

    if out.status == CiFixStatus::Unfixable
        && out
            .blocking_reason
            .as_deref()
            .is_none_or(|s| s.trim().is_empty())
    {
        errors.push("status 'unfixable' requires a non-empty 'blocking_reason'".to_string());
    }

    finish_validation(errors)
}

fn validate_conflict_resolution(out: &ConflictResolutionOutput) -> Result<(), StageOutputError> {
    let mut errors = Vec::new();
    validate_common_envelope(
        out.schema_version,
        out.stage,
        Stage::ConflictResolution,
        &out.summary,
        &mut errors,
    );

    if out.status == ConflictResolutionStatus::Unresolvable
        && out
            .blocking_reason
            .as_deref()
            .is_none_or(|s| s.trim().is_empty())
    {
        errors.push("status 'unresolvable' requires a non-empty 'blocking_reason'".to_string());
    }

    finish_validation(errors)
}

fn validate_followup(out: &FollowupOutput) -> Result<(), StageOutputError> {
    let mut errors = Vec::new();
    validate_common_envelope(
        out.schema_version,
        out.stage,
        Stage::Followup,
        &out.summary,
        &mut errors,
    );

    if out.proposals.len() > MAX_FOLLOWUP_PROPOSALS {
        errors.push(format!(
            "proposals must contain at most {MAX_FOLLOWUP_PROPOSALS} items, got {}",
            out.proposals.len()
        ));
    }

    for (idx, p) in out.proposals.iter().enumerate() {
        if p.title.trim().is_empty() {
            errors.push(format!("proposals[{idx}].title must be non-empty"));
        }
        if p.rationale.trim().is_empty() {
            errors.push(format!("proposals[{idx}].rationale must be non-empty"));
        }
        if p.body_markdown.trim().is_empty() {
            errors.push(format!("proposals[{idx}].body_markdown must be non-empty"));
        }
    }

    finish_validation(errors)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wrap_sentinels(json: &str) -> String {
        format!(
            "Reasoning...\n\n{OUTPUT_START_SENTINEL}\n```json\n{json}\n```\n{OUTPUT_END_SENTINEL}\n"
        )
    }

    #[test]
    fn extracts_last_sentinel_block_and_validates_all_readiness_verdicts() {
        let ready = wrap_sentinels(
            r#"{"schema_version":1,"stage":"readiness","summary":"Ready to build.","verdict":"ready","questions":[],"resolution_evidence":[],"complexity_rationale":null}"#,
        );
        let parsed = parse_and_validate_stage_output(
            Stage::Readiness,
            &ready,
            &OutputValidationContext::default(),
        )
        .unwrap();
        assert_eq!(parsed.source, ExtractionSource::Sentinels);
        assert!(matches!(
            parsed.output,
            StageOutput::Readiness(ReadinessOutput {
                verdict: ReadinessVerdict::Ready,
                ..
            })
        ));

        // Contradictory ready with question fails
        let bad_ready = wrap_sentinels(
            r#"{"schema_version":1,"stage":"readiness","summary":"Bad","verdict":"ready","questions":[{"id":"q1","topic":"t","question":"?"}]}"#,
        );
        assert!(matches!(
            parse_and_validate_stage_output(
                Stage::Readiness,
                &bad_ready,
                &OutputValidationContext::default()
            ),
            Err(StageOutputError::ValidationFailed { .. })
        ));

        // already_resolved requires evidence
        let resolved = wrap_sentinels(
            r#"{"schema_version":1,"stage":"readiness","summary":"Already done.","verdict":"already_resolved","resolution_evidence":[{"criterion":"c1","evidence":"commit abc","refs":["src/a.rs"]}]}"#,
        );
        assert!(
            parse_and_validate_stage_output(
                Stage::Readiness,
                &resolved,
                &OutputValidationContext::default()
            )
            .is_ok()
        );

        // too_complex requires complexity_rationale
        let complex = wrap_sentinels(
            r#"{"schema_version":1,"stage":"readiness","summary":"Split needed.","verdict":"too_complex","complexity_rationale":"Spans 4 subsystems.","suggested_subtasks":["Part A","Part B"]}"#,
        );
        assert!(
            parse_and_validate_stage_output(
                Stage::Readiness,
                &complex,
                &OutputValidationContext::default()
            )
            .is_ok()
        );
    }

    #[test]
    fn review_suggested_code_rejects_only_nul_at_schema_validation() {
        let mut review: ReviewOutput = serde_json::from_str(
            r#"{"schema_version":1,"stage":"review","summary":"bug","verdict":"request_changes","review_body":"Fix","findings":[{"severity":"blocking","path":"a","line":1,"comment":"bug","suggestion":"explain","suggested_code":"  x\r\n"}]}"#,
        ).unwrap();
        assert_eq!(review.findings[0].suggestion.as_deref(), Some("explain"));
        assert_eq!(
            review.findings[0].suggested_code.as_deref(),
            Some("  x\r\n")
        );
        for code in ["", "\u{7f}", "```suggestion\nbad\n```"] {
            review.findings[0].suggested_code = Some(code.into());
            validate_review(&review).unwrap();
        }
        review.findings[0].suggested_code = Some("x\0y".into());
        assert!(validate_review(&review).is_err());
    }

    #[test]
    fn review_blocking_finding_consistency_enforced() {
        let contradictory = wrap_sentinels(
            r#"{"schema_version":1,"stage":"review","summary":"Looks ok","verdict":"approve","review_body":"LGTM","findings":[{"severity":"blocking","path":"src/a.rs","line":10,"comment":"bug"}]}"#,
        );
        assert!(matches!(
            parse_and_validate_stage_output(
                Stage::Review,
                &contradictory,
                &OutputValidationContext::default()
            ),
            Err(StageOutputError::ValidationFailed { .. })
        ));

        let valid_rc = wrap_sentinels(
            r#"{"schema_version":1,"stage":"review","summary":"1 blocking bug","verdict":"request_changes","review_body":"Fix lock expiry","findings":[{"severity":"blocking","path":"src/a.rs","line":10,"comment":"off by one"}]}"#,
        );
        let parsed = parse_and_validate_stage_output(
            Stage::Review,
            &valid_rc,
            &OutputValidationContext::default(),
        )
        .unwrap();
        if let StageOutput::Review(rev) = parsed.output {
            assert_eq!(rev.findings[0].side, DiffSide::Right);
        } else {
            panic!("expected review output");
        }
    }

    #[test]
    fn stage4_verification_requires_exact_coverage_and_keeps_unfixed_items_blocking() {
        use serde_json::json;
        let mut ctx = OutputValidationContext::default();
        let head = "a".repeat(40);
        ctx.review = Some(ReviewVerificationScope {
            repo: "org/repo".into(),
            pr_number: 10,
            head_sha: head.clone(),
            targets: [(3, "comment:4"), (3, "body:1"), (5, "body:3")]
                .map(|(review_id, id)| ReviewTarget {
                    review_id,
                    finding_id: id.into(),
                    source: String::new(),
                })
                .to_vec(),
            diff: crate::convergence::parse_diff_commentable_lines(
                "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -1 +1 @@\n-old\n+new\n",
            ),
        });
        let item = |review, id, explanation| {
            json!({
                "review_id":review, "finding_id":id, "outcome":"addressed", "path":"a.rs",
                "line":1, "side":"RIGHT", "explanation":explanation,
                "regression_check":"Valid rows still pass through the filter."
            })
        };
        let mut output = json!({
            "schema_version":1,"stage":"review","summary":"Fixed","review_body":"Confirmed.",
            "verdict":"approve","findings":[],
            "verification":{"repo":"org/repo","pr_number":10,"head_sha":head,"items":[
                item(3,"comment:4","Invalid documents now yield an empty list."),
                item(3,"body:1","The fallible parser no longer aborts discovery."),
                item(5,"body:3","Filtering preserves the original ordering of candidates.")
            ]}
        });
        let valid = |out: &serde_json::Value| {
            parse_and_validate_stage_output(Stage::Review, &wrap_sentinels(&out.to_string()), &ctx)
                .is_ok()
        };
        assert!(valid(&output));
        for (pointer, value) in [
            ("/verification/repo", json!("org/other")),
            ("/verification/pr_number", json!(11)),
            ("/verification/head_sha", json!("b".repeat(40))),
            ("/verification/items/0/review_id", json!(5)),
            ("/verification/items/1/finding_id", json!("comment:4")),
            ("/verification/items/1/explanation", json!("LGTM")),
            ("/verification/items/1/line", json!(100)),
            ("/verification/items/1/regression_check", json!("")),
        ] {
            let mut wrong = output.clone();
            *wrong.pointer_mut(pointer).unwrap() = value;
            assert!(!valid(&wrong), "{pointer}");
        }
        let mut omitted = output.clone();
        omitted["verification"]["items"]
            .as_array_mut()
            .unwrap()
            .remove(1);
        assert!(!valid(&omitted));
        output["verification"]["items"][1]["outcome"] = json!("unresolved");
        assert!(!valid(&output));
        output["verdict"] = json!("request_changes");
        output["findings"] =
            json!([{"severity":"blocking","path":"a.rs","line":1,"comment":"Still aborts."}]);
        assert!(!valid(&output));
        output["verification"]["items"][1]["blocking_finding_index"] = json!(0);
        assert!(valid(&output));
    }

    fn parse_addressed_feedback(
        ctx: &OutputValidationContext,
        ids: &[&str],
    ) -> Result<ParsedStageOutput, StageOutputError> {
        let dispositions: Vec<_> = ids
            .iter()
            .map(|id| {
                serde_json::json!({"thread_id": id, "action": "implemented", "rationale": "Fixed."})
            })
            .collect();
        let response = wrap_sentinels(
            &serde_json::json!({
                "schema_version": 1, "stage": "feedback", "summary": "Handled.",
                "status": "addressed", "dispositions": dispositions
            })
            .to_string(),
        );
        parse_and_validate_stage_output(Stage::Feedback, &response, ctx)
    }

    #[test]
    fn feedback_rejects_superseded_or_duplicate_ids_alongside_current_feedback() {
        let ctx = OutputValidationContext {
            expected_unresolved_thread_ids: vec!["T1".into(), "review:503".into()],
            ..Default::default()
        };
        for extra in ["review:502", "unknown", "T1", "review:503"] {
            assert!(
                matches!(
                    parse_addressed_feedback(&ctx, &["review:503", "T1", extra]),
                    Err(StageOutputError::ValidationFailed { .. })
                ),
                "accepted extra disposition for {extra}"
            );
        }
        assert!(matches!(
            parse_addressed_feedback(&ctx, &["review:503", "t1"]),
            Err(StageOutputError::ValidationFailed { .. })
        ));
        parse_addressed_feedback(&ctx, &["review:503", "T1"]).unwrap();
    }

    #[test]
    fn feedback_requires_no_dispositions_without_actionable_ids() {
        let ctx = OutputValidationContext::default();
        parse_addressed_feedback(&ctx, &[]).unwrap();
        assert!(matches!(
            parse_addressed_feedback(&ctx, &["review:502"]),
            Err(StageOutputError::ValidationFailed { .. })
        ));
    }

    #[test]
    fn feedback_blocked_requires_a_reason_but_not_dispositions() {
        let ctx = OutputValidationContext {
            expected_unresolved_thread_ids: vec!["T1".into()],
            ..Default::default()
        };
        let blocked = wrap_sentinels(
            r#"{"schema_version":1,"stage":"feedback","summary":"Blocked","status":"blocked","blocking_reason":"Need clarification."}"#,
        );
        parse_and_validate_stage_output(Stage::Feedback, &blocked, &ctx).unwrap();
        let missing_reason = blocked.replace("Need clarification.", "");
        assert!(matches!(
            parse_and_validate_stage_output(Stage::Feedback, &missing_reason, &ctx),
            Err(StageOutputError::ValidationFailed { .. })
        ));
    }

    #[test]
    fn feedback_requires_all_unresolved_threads_and_followup_enforces_cap_and_conventions() {
        let feedback = wrap_sentinels(
            r#"{"schema_version":1,"stage":"feedback","summary":"Handled 1","status":"addressed","dispositions":[{"thread_id":"T1","action":"implemented","rationale":"fixed"}],"commits_created":true}"#,
        );
        let ctx = OutputValidationContext {
            expected_unresolved_thread_ids: vec!["T1".to_string(), "T2".to_string()],
            ..Default::default()
        };
        assert!(matches!(
            parse_and_validate_stage_output(Stage::Feedback, &feedback, &ctx),
            Err(StageOutputError::ValidationFailed { .. })
        ));

        // Followup with conventions category + cap of 5
        let valid_followup = wrap_sentinels(
            r#"{"schema_version":1,"stage":"followup","summary":"1 guide update","proposals":[{"category":"conventions","title":"Document lock rule","rationale":"Came up in review","subsystems":["agent"],"body_markdown":"Add note to AGENTS.md","source_refs":["PR #1"]}]}"#,
        );
        assert!(
            parse_and_validate_stage_output(
                Stage::Followup,
                &valid_followup,
                &OutputValidationContext::default()
            )
            .is_ok()
        );

        let too_many_proposals = wrap_sentinels(
            r#"{"schema_version":1,"stage":"followup","summary":"6 items","proposals":[
                {"category":"bug","title":"1","rationale":"r","body_markdown":"b"},
                {"category":"bug","title":"2","rationale":"r","body_markdown":"b"},
                {"category":"bug","title":"3","rationale":"r","body_markdown":"b"},
                {"category":"bug","title":"4","rationale":"r","body_markdown":"b"},
                {"category":"bug","title":"5","rationale":"r","body_markdown":"b"},
                {"category":"bug","title":"6","rationale":"r","body_markdown":"b"}
            ]}"#,
        );
        assert!(matches!(
            parse_and_validate_stage_output(
                Stage::Followup,
                &too_many_proposals,
                &OutputValidationContext::default()
            ),
            Err(StageOutputError::ValidationFailed { .. })
        ));
    }

    #[test]
    fn conflict_resolution_parses_legacy_and_updated_pr_metadata() {
        let parse = |json| {
            let parsed = parse_and_validate_stage_output(
                Stage::ConflictResolution,
                &wrap_sentinels(json),
                &OutputValidationContext::default(),
            )
            .unwrap();
            let StageOutput::ConflictResolution(output) = parsed.output else {
                panic!("expected conflict resolution output");
            };
            output
        };
        let legacy = parse(
            r#"{"schema_version":1,"stage":"conflict_resolution","summary":"Merged","status":"resolved"}"#,
        );
        assert_eq!(legacy.pr_title, None);
        assert_eq!(legacy.pr_summary_bullets, None);

        let updated = parse(
            r#"{"schema_version":1,"stage":"conflict_resolution","summary":"Renumbered ADR","status":"resolved","pr_title":"feat(adr): add ADR 0013","pr_summary_bullets":["Document ADR 0013"]}"#,
        );
        assert_eq!(updated.pr_title.as_deref(), Some("feat(adr): add ADR 0013"));
        assert_eq!(
            updated.pr_summary_bullets,
            Some(vec!["Document ADR 0013".to_string()])
        );
    }

    #[test]
    fn feedback_optional_pr_metadata_deserializes_with_backward_compatibility() {
        // Legacy payload omitting pr_title and pr_summary_bullets still parses with None defaults.
        let legacy = wrap_sentinels(
            r#"{"schema_version":1,"stage":"feedback","summary":"Handled","status":"addressed","dispositions":[{"thread_id":"T1","action":"implemented","rationale":"fixed"}],"commits_created":false}"#,
        );
        let ctx = OutputValidationContext {
            expected_unresolved_thread_ids: vec!["T1".to_string()],
            ..Default::default()
        };
        let parsed = parse_and_validate_stage_output(Stage::Feedback, &legacy, &ctx).unwrap();
        let StageOutput::Feedback(fb) = parsed.output else {
            panic!("expected feedback output");
        };
        assert_eq!(fb.pr_title, None);
        assert_eq!(fb.pr_summary_bullets, None);

        // Payload supplying pr_title and pr_summary_bullets parses both fields cleanly.
        let with_meta = wrap_sentinels(
            r#"{"schema_version":1,"stage":"feedback","summary":"Updated PR metadata","status":"addressed","dispositions":[{"thread_id":"T1","action":"implemented","rationale":"Updated title and summary"}],"commits_created":false,"pr_title":"feat(adr): add ADR 0014","pr_summary_bullets":["Add ADR 0014 visual review spec","Remove deferred gates section"]}"#,
        );
        let parsed = parse_and_validate_stage_output(Stage::Feedback, &with_meta, &ctx).unwrap();
        let StageOutput::Feedback(fb) = parsed.output else {
            panic!("expected feedback output");
        };
        assert_eq!(fb.pr_title.as_deref(), Some("feat(adr): add ADR 0014"));
        assert_eq!(
            fb.pr_summary_bullets,
            Some(vec![
                "Add ADR 0014 visual review spec".to_string(),
                "Remove deferred gates section".to_string(),
            ])
        );
    }

    #[test]
    fn narrow_trailing_json_fallback_used_only_when_schema_version_and_stage_match() {
        let trailing = "Here is the result:\n\n```json\n{\"schema_version\":1,\"stage\":\"ci_fix\",\"summary\":\"Fixed lint\",\"status\":\"fixed\"}\n```\n";
        let parsed = parse_and_validate_stage_output(
            Stage::CiFix,
            trailing,
            &OutputValidationContext::default(),
        )
        .unwrap();
        assert_eq!(parsed.source, ExtractionSource::TrailingJsonFallback);

        // Wrong stage in trailing fence -> MissingOutput
        assert!(matches!(
            parse_and_validate_stage_output(
                Stage::Readiness,
                trailing,
                &OutputValidationContext::default()
            ),
            Err(StageOutputError::MissingOutput)
        ));
    }

    #[test]
    fn ci_fix_transient_flake_parses_and_requires_non_empty_root_cause() {
        let valid = wrap_sentinels(
            r#"{"schema_version":1,"stage":"ci_fix","summary":"Non-reproducible SIGBUS in Vitest fork","status":"transient_flake","root_cause":"Transient SIGBUS crash in Node worker fork; ./tools/check passed cleanly on unchanged HEAD.","failing_checks":["./tools/check"],"tests_run":[{"command":"./tools/check","passed":true,"notes":"Passed on rerun"}]}"#,
        );
        let parsed = parse_and_validate_stage_output(
            Stage::CiFix,
            &valid,
            &OutputValidationContext::default(),
        )
        .unwrap();
        let StageOutput::CiFix(out) = parsed.output else {
            panic!("expected ci_fix output");
        };
        assert_eq!(out.status, CiFixStatus::TransientFlake);
        assert_eq!(
            serde_json::to_string(&out.status).unwrap(),
            "\"transient_flake\""
        );

        // Missing root_cause -> ValidationFailed
        let missing_rc = wrap_sentinels(
            r#"{"schema_version":1,"stage":"ci_fix","summary":"Flake","status":"transient_flake"}"#,
        );
        assert!(matches!(
            parse_and_validate_stage_output(
                Stage::CiFix,
                &missing_rc,
                &OutputValidationContext::default()
            ),
            Err(StageOutputError::ValidationFailed { .. })
        ));

        // Whitespace-only root_cause -> ValidationFailed
        let blank_rc = wrap_sentinels(
            r#"{"schema_version":1,"stage":"ci_fix","summary":"Flake","status":"transient_flake","root_cause":"   "}"#,
        );
        assert!(matches!(
            parse_and_validate_stage_output(
                Stage::CiFix,
                &blank_rc,
                &OutputValidationContext::default()
            ),
            Err(StageOutputError::ValidationFailed { .. })
        ));
    }
}
