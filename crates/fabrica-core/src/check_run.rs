//! ADR 0020: deterministic, append-only GitHub Check Run payloads.

use crate::attempt::is_valid_sha40;
use crate::config::{GitHubCheckRunsConfig, GitHubCheckRunsMode};
use crate::secret::SecretRedactor;
use crate::telemetry::compute_issue_trace_id;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::fmt::Write as _;
use std::sync::LazyLock;

const TEXT_BYTES: usize = 32_768;
const BATCH_SIZE: usize = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckGate {
    LocalCheck,
    TestValidity,
    PeerReview,
    HumanMergeGate,
}

impl CheckGate {
    pub const fn slug(self) -> &'static str {
        match self {
            Self::LocalCheck => "local-check",
            Self::TestValidity => "test-validity",
            Self::PeerReview => "peer-review",
            Self::HumanMergeGate => "human-merge-gate",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckConclusion {
    Success,
    Failure,
    Skipped,
    Neutral,
    Cancelled,
    ActionRequired,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AnnotationLevel {
    Failure,
    Warning,
    Notice,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckAnnotation {
    pub path: String,
    pub start_line: u32,
    pub end_line: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_column: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_column: Option<u32>,
    pub annotation_level: AnnotationLevel,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub message: String,
}

pub(crate) fn normalized_path(raw: &str) -> Option<String> {
    let path = raw.trim().replace('\\', "/");
    if path.starts_with('/')
        || path.ends_with('/')
        || path.contains(':')
        || path.contains(char::is_control)
    {
        return None;
    }
    let mut parts = Vec::new();
    for part in path.split('/') {
        match part {
            ".." => return None,
            "" | "." => (),
            _ => parts.push(part),
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

impl CheckAnnotation {
    fn normalize(&mut self) -> Option<()> {
        self.path = normalized_path(&self.path)?;
        if self.start_line == 0 || self.end_line < self.start_line || self.message.trim().is_empty()
        {
            return None;
        }
        if self.start_line != self.end_line {
            self.start_column = None;
            self.end_column = None;
        } else if self.start_column == Some(0)
            || self
                .end_column
                .is_some_and(|end| self.start_column.is_none_or(|start| end < start))
        {
            return None;
        }
        Some(())
    }

    // GitHub's persisted identity excludes titles and columns.
    fn key(&self) -> (String, u32, u32, AnnotationLevel, &str) {
        (
            normalized_path(&self.path).unwrap_or_else(|| self.path.clone()),
            self.start_line,
            self.end_line,
            self.annotation_level,
            &self.message,
        )
    }
}

fn decode_command(value: &str) -> String {
    value
        .replace("%0D", "\r")
        .replace("%0A", "\n")
        .replace("%25", "%")
}

fn workflow_annotation(line: &str) -> Option<CheckAnnotation> {
    let (command, message) = line.strip_prefix("::")?.split_once("::")?;
    let (kind, properties) = command.split_once(' ')?;
    let level = match kind {
        "error" => AnnotationLevel::Failure,
        "warning" => AnnotationLevel::Warning,
        "notice" => AnnotationLevel::Notice,
        _ => return None,
    };
    let (mut path, mut start, mut end, mut col, mut end_col, mut title) = Default::default();
    for property in properties.split(',') {
        let (key, value) = property.trim().split_once('=')?;
        let decoded = || decode_command(&value.replace("%2C", ",").replace("%3A", ":"));
        match key {
            "file" => path = Some(decoded()),
            "line" => start = Some(value.parse().ok()?),
            "endLine" => end = Some(value.parse().ok()?),
            "col" => col = Some(value.parse().ok()?),
            "endColumn" => end_col = Some(value.parse().ok()?),
            "title" => title = Some(decoded()),
            _ => (),
        }
    }
    let start_line = start?;
    Some(CheckAnnotation {
        path: path?,
        start_line,
        end_line: end.unwrap_or(start_line),
        start_column: col,
        end_column: end_col,
        annotation_level: level,
        title,
        message: decode_command(message),
    })
}

/// Parse only explicit workflow commands or compiler diagnostics on changed files.
/// Keep the original log as `CheckRunRequest::text` for diagnostics without coordinates.
pub fn parse_check_annotations(log: &str, changed_files: &[String]) -> Vec<CheckAnnotation> {
    static DIAGNOSTIC: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^([^:]+):([0-9]+)(?::([0-9]+))?:\s*(error|warning):\s*(.+)$")
            .expect("valid regex")
    });
    let changed: HashSet<_> = changed_files
        .iter()
        .filter_map(|p| normalized_path(p))
        .collect();
    log.lines()
        .filter_map(|line| {
            let line = line.trim();
            let workflow = line.starts_with("::");
            let mut annotation = if workflow {
                workflow_annotation(line)?
            } else {
                let capture = DIAGNOSTIC.captures(line)?;
                let start_line = capture[2].parse().ok()?;
                CheckAnnotation {
                    path: capture[1].to_string(),
                    start_line,
                    end_line: start_line,
                    start_column: capture
                        .get(3)
                        .map(|m| m.as_str().parse())
                        .transpose()
                        .ok()?,
                    end_column: None,
                    annotation_level: if &capture[4] == "error" {
                        AnnotationLevel::Failure
                    } else {
                        AnnotationLevel::Warning
                    },
                    title: None,
                    message: capture[5].to_string(),
                }
            };
            annotation.normalize()?;
            (workflow || changed.contains(&annotation.path)).then_some(annotation)
        })
        .collect()
}

#[derive(Clone, Copy)]
enum Budget {
    Chars(usize),
    Bytes(usize),
}

fn bounded(value: &str, budget: Budget) -> String {
    let cut_at = |reserved| match budget {
        Budget::Chars(limit) => value
            .char_indices()
            .nth(limit - reserved)
            .map_or(value.len(), |(index, _)| index),
        Budget::Bytes(limit) => value.floor_char_boundary(limit - reserved),
    };
    if cut_at(0) == value.len() {
        return value.to_owned();
    }
    let reserve = format!("... (truncated; {} bytes omitted)", value.len()).len();
    let cut = cut_at(reserve);
    format!(
        "{}... (truncated; {} bytes omitted)",
        &value[..cut],
        value.len() - cut
    )
}

pub struct CheckRunRequest<'a> {
    pub gate: CheckGate,
    pub issue_number: u64,
    /// Zero before the PR has been opened.
    pub pr_number: u64,
    pub head_sha: &'a str,
    /// `None` starts an in-progress review; a conclusion completes the run.
    pub conclusion: Option<CheckConclusion>,
    pub title: &'a str,
    pub summary: &'a str,
    pub text: Option<&'a str>,
    pub annotations: Vec<CheckAnnotation>,
    pub config: GitHubCheckRunsConfig,
}

pub struct PreparedCheckRun {
    pub name: String,
    pub head_sha: String,
    external_id: String,
    conclusion: Option<CheckConclusion>,
    title: String,
    summary: String,
    text: Option<String>,
    annotations: Vec<CheckAnnotation>,
    max_annotations: usize,
}

pub struct CheckRunPlan {
    pub payloads: Vec<Value>,
    pub annotations_count: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub struct CheckRunResult {
    pub check_run_id: u64,
    pub updated: bool,
    pub annotations_count: usize,
}

#[derive(Debug, thiserror::Error)]
#[error("GitHub Check Run publication failed: {details}")]
pub struct CheckRunError {
    pub http_status: Option<u16>,
    pub details: String,
}

impl CheckRunRequest<'_> {
    pub fn prepare(
        &self,
        repo: &str,
        redactor: &SecretRedactor,
    ) -> Result<PreparedCheckRun, String> {
        self.config.validate().map_err(|e| e.to_string())?;
        if self.config.mode == GitHubCheckRunsMode::Off {
            return Err("GitHub Check Runs are disabled".into());
        }
        if !is_valid_sha40(self.head_sha) || self.issue_number == 0 || self.title.trim().is_empty()
        {
            return Err(
                "expected a full head SHA, positive issue number and nonempty check title".into(),
            );
        }
        let slug = self.gate.slug();
        let trace = compute_issue_trace_id(repo, self.issue_number);
        let prefix = &trace[..16];
        let mut summary = format!("Trace: `{prefix}`\n\n{}", redactor.redact(self.summary));
        let mut annotations = Vec::new();
        if self.config.annotations
            && matches!(self.gate, CheckGate::LocalCheck | CheckGate::TestValidity)
        {
            for mut item in self.annotations.iter().cloned() {
                item.message = bounded(&redactor.redact(&item.message), Budget::Bytes(1024));
                item.title = item
                    .title
                    .map(|t| bounded(&redactor.redact(&t), Budget::Chars(255)));
                if item.normalize().is_none() || redactor.redact(&item.path) != item.path {
                    let _ = write!(summary, "\n\n{}", item.message);
                    continue;
                }
                annotations.push(item);
            }
            annotations.sort_by(|a, b| {
                (a.annotation_level, &a.path, a.start_line, &a.title).cmp(&(
                    b.annotation_level,
                    &b.path,
                    b.start_line,
                    &b.title,
                ))
            });
        }
        Ok(PreparedCheckRun {
            name: format!("fabrica/{slug}"),
            head_sha: self.head_sha.to_owned(),
            external_id: format!(
                "fabrica:v1:{slug}:{}:{}:{prefix}",
                self.issue_number, self.pr_number
            ),
            conclusion: self.conclusion,
            title: bounded(&redactor.redact(self.title), Budget::Chars(128)),
            summary,
            text: self
                .text
                .map(|s| bounded(&redactor.redact(s), Budget::Bytes(TEXT_BYTES))),
            annotations,
            max_annotations: self.config.max_annotations,
        })
    }
}

impl PreparedCheckRun {
    pub fn has_annotations(&self) -> bool {
        !self.annotations.is_empty()
    }

    /// `None` creates a run; `Some` reconciles against all persisted rows, including duplicates.
    pub fn plan(&self, existing: Option<&[CheckAnnotation]>) -> CheckRunPlan {
        let persisted = existing.unwrap_or_default();
        let mut keys: HashSet<_> = persisted.iter().map(CheckAnnotation::key).collect();
        let mut missing: Vec<_> = self
            .annotations
            .iter()
            .filter(|a| keys.insert(a.key()))
            .collect();
        let remaining = self.max_annotations.saturating_sub(persisted.len());
        let omitted = missing.len().saturating_sub(remaining);
        missing.truncate(remaining);
        let notice = if omitted == 0 {
            String::new()
        } else {
            format!(
                "\n\n+{omitted} additional diagnostic(s) omitted; inspect output.text or local check logs"
            )
        };
        let summary = bounded(&self.summary, Budget::Bytes(TEXT_BYTES - notice.len())) + &notice;
        let mut body = json!({
            "name": self.name, "external_id": self.external_id,
            "status": if self.conclusion.is_some() { "completed" } else { "in_progress" },
            "output": {"title": self.title, "summary": summary}
        });
        if let Some(conclusion) = self.conclusion {
            body["conclusion"] = json!(conclusion);
        }
        if let Some(text) = &self.text {
            body["output"]["text"] = json!(text);
        }
        let mut payloads = Vec::new();
        for chunk in missing.chunks(BATCH_SIZE) {
            body["output"]["annotations"] = json!(chunk);
            payloads.push(body.clone());
        }
        if payloads.is_empty() {
            payloads.push(body);
        }
        if existing.is_none() {
            payloads[0]["head_sha"] = json!(self.head_sha);
        }
        CheckRunPlan {
            payloads,
            annotations_count: persisted.len() + missing.len(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> CheckRunRequest<'static> {
        CheckRunRequest {
            gate: CheckGate::LocalCheck,
            issue_number: 12,
            pr_number: 0,
            head_sha: "abcdef0123456789abcdef0123456789abcdef01",
            conclusion: Some(CheckConclusion::Failure),
            title: "Local checks",
            summary: "Failed",
            text: None,
            annotations: vec![],
            config: GitHubCheckRunsConfig::default(),
        }
    }

    #[test]
    fn check_run_parsers_require_precise_locations_and_scope_only_plain_diagnostics() {
        let parsed = parse_check_annotations(
            "::warning file=src/a%2Cb.rs,line=3,endLine=5,col=6,title=one%3Atwo::bad%0Aline\n\
             ::notice file=./README.md,line=2::note\n\
             ./src/lib.rs:12:3: error: wrong: type\n\
             src/lib.rs:13: warning: unused\n\
             src/other.rs:2: error: unrelated\n\
             ::error file=../src/lib.rs,line=2::invalid\n\
             ::notice file=/tmp/file,line=1::invalid\n\
             ::warning file=C:\\src\\lib.rs,line=1::invalid\n\
             ::error file=.,line=4::invalid\n\
             ::error file=src/lib.rs::no line\n\
             ::warning file=src/lib.rs,line=2,endLine=1::invalid\n\
             src/lib.rs:0: error: invalid\n\
             src/lib.rs:2: notice: not a compiler warning\n\
             some prose: src/lib.rs:2: error: noise",
            &["src/lib.rs".into()],
        );
        assert_eq!(parsed.len(), 4);
        assert_eq!(parsed[0].path, "src/a,b.rs");
        assert_eq!(parsed[0].title.as_deref(), Some("one:two"));
        assert_eq!(parsed[0].message, "bad\nline");
        assert_eq!(parsed[0].end_line, 5);
        assert_eq!(parsed[0].start_column, None);
        assert_eq!(parsed[1].path, "README.md");
        assert_eq!(parsed[2].start_column, Some(3));
        assert_eq!(parsed[2].message, "wrong: type");
        assert_eq!(parsed[3].annotation_level, AnnotationLevel::Warning);
    }

    #[test]
    fn check_run_peer_review_progress_and_completion_leave_findings_in_threads() {
        let mut req = request();
        req.gate = CheckGate::PeerReview;
        req.conclusion = None;
        req.annotations = parse_check_annotations("::error file=a,line=1::finding", &[]);
        let redactor = SecretRedactor::new();
        let started = req.prepare("example/demo", &redactor).unwrap().plan(None);
        let post = &started.payloads[0];
        assert_eq!(post["status"], "in_progress");
        assert!(post.get("conclusion").is_none());
        assert!(post["output"].get("annotations").is_none());
        req.conclusion = Some(CheckConclusion::Success);
        let finished = req
            .prepare("example/demo", &redactor)
            .unwrap()
            .plan(Some(&[]));
        let patch = &finished.payloads[0];
        assert_eq!(patch["status"], "completed");
        assert_eq!(patch["conclusion"], "success");
        assert!(patch.get("head_sha").is_none());
        assert_eq!(post["external_id"], patch["external_id"]);
    }

    #[test]
    fn check_run_payload_prioritizes_deduplicates_and_budgets_after_redaction() {
        let mut redactor = SecretRedactor::new();
        redactor.register_str("sensitive");
        let long = format!("sensitive{}", "é".repeat(33_000));
        let mut req = request();
        req.config.max_annotations = 2;
        req.title = &long;
        req.summary = &long;
        req.text = Some(&long);
        req.annotations = parse_check_annotations(
            &format!(
                "::notice file=z,line=1::note\n::warning file=a,line=1::warning\n\
                     ::error file=z,line=2,title=second::failed\n::error file=z,line=2,title=first::failed\n\
                     ::error file=a,line=3,title={long}::{long}"
            ),
            &[],
        );
        let prepared = req.prepare("example/demo", &redactor).unwrap();
        let body = &prepared.plan(None).payloads[0];
        let trace = compute_issue_trace_id("example/demo", 12);
        assert_eq!(
            body["external_id"],
            format!("fabrica:v1:local-check:12:0:{}", &trace[..16])
        );
        assert!(!body.to_string().contains("sensitive"));
        let output = &body["output"];
        let annotations = output["annotations"].as_array().unwrap();
        assert_eq!(annotations.len(), 2);
        assert_eq!(annotations[0]["path"], "a");
        assert_eq!(annotations[1]["title"], "first");
        assert!(
            output["summary"]
                .as_str()
                .unwrap()
                .contains("+2 additional diagnostic(s) omitted")
        );
        for (value, max) in [(&output["title"], 128), (&annotations[0]["title"], 255)] {
            let s = value.as_str().unwrap();
            assert!(s.chars().count() <= max && s.contains("bytes omitted)"));
        }
        for (value, max) in [
            (&output["summary"], 32768),
            (&output["text"], 32768),
            (&annotations[0]["message"], 1024),
        ] {
            let s = value.as_str().unwrap();
            assert!(s.len() <= max && s.contains("bytes omitted)") && s.contains("[REDACTED]"));
        }
        req.config.annotations = false;
        let disabled = req.prepare("example/demo", &redactor).unwrap();
        assert!(
            disabled.plan(None).payloads[0]["output"]
                .get("annotations")
                .is_none()
        );
        req.head_sha = "main";
        assert!(req.prepare("example/demo", &redactor).is_err());
    }
}
