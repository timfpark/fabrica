//! Advisory evidence for one Cargo integration-test binary (ADR 0010).

use crate::config::RustTestSuite;
use crate::marker::{format_kv_marker, strip_non_executable_markdown};
use serde::Deserialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Declarations {
    pub change_class: Option<String>,
    pub regression_tests: Vec<DeclaredTest>,
    pub intentional_test_removals: Vec<Removal>,
    #[serde(skip)]
    pub invalid: bool,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct DeclaredTest {
    pub suite: String,
    pub test_id: String,
    pub kind: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct Removal {
    pub suite: String,
    pub test_id: String,
    pub reason: String,
}

impl Declarations {
    pub fn extend(&mut self, other: Self) {
        self.invalid |= other.invalid;
        if other.change_class.as_deref() == Some("bug_fix") {
            self.change_class = other.change_class;
        }
        self.regression_tests.extend(other.regression_tests);
        self.intentional_test_removals
            .extend(other.intentional_test_removals);
    }
}

#[derive(Debug)]
pub struct CommandOutput {
    pub stdout: String,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
}

pub type Listing = BTreeMap<String, bool>; // canonical ID -> ignored
pub type Results = BTreeMap<String, Outcome>;

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Outcome {
    Passed,
    AssertionFailure,
    OtherFailure,
}

pub type Verification<T> = Result<T, &'static str>;
pub const SETUP: &str = "setup_or_infra_error";
pub const ZERO: &str = "vacuous_zero_executed";

fn canonical_id(suite: &RustTestSuite, name: &str) -> Verification<String> {
    let id = format!("{}/{name}", suite.binary_id());
    if id.len() > 256
        || name.is_empty()
        || name.starts_with('-')
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b':'))
    {
        return Err("unsupported_test_id");
    }
    Ok(id)
}

impl CommandOutput {
    fn check(&self, run: bool) -> Verification<()> {
        if self.timed_out {
            return Err("timeout");
        }
        match self.exit_code {
            Some(0) => Ok(()),
            Some(100) if run => Ok(()),
            Some(101) => Err("compile_error"),
            Some(4) => Err(ZERO),
            _ => Err(SETUP),
        }
    }

    pub fn listing(&self, suite: &RustTestSuite) -> Verification<Listing> {
        self.check(false)?;
        let report: Value = serde_json::from_str(&self.stdout).map_err(|_| SETUP)?;
        let suites = report["rust-suites"].as_object().ok_or(SETUP)?;
        let binary = suite.binary_id();
        let entry = suites.get(&binary).ok_or("unsupported_target")?;
        if suites.len() != 1
            || entry["kind"] != "test"
            || entry["status"] != "listed"
            || entry["binary-id"] != binary
        {
            return Err("unsupported_target");
        }
        let tests = entry["testcases"].as_object().ok_or(SETUP)?;
        if report["test-count"] != tests.len() {
            return Err(SETUP);
        }
        tests
            .iter()
            .map(|(name, test)| {
                Ok((
                    canonical_id(suite, name)?,
                    test["ignored"].as_bool().ok_or(SETUP)?,
                ))
            })
            .collect()
    }

    pub fn results(&self, suite: &RustTestSuite) -> Verification<Results> {
        self.check(true)?;
        let mut results = Results::new();
        let prefix = format!("{}$", suite.binary_id());
        // Nextest may split one binary into multiple suite frames around ignored tests.
        let mut frame = None;
        let mut failures = 0;
        for line in self.stdout.lines() {
            let row: Value = serde_json::from_str(line).map_err(|_| SETUP)?;
            match (row["type"].as_str(), row["event"].as_str()) {
                (Some("suite"), Some("started")) if frame.is_none() => {
                    frame = Some((0_usize, 0_usize));
                }
                (Some("test"), Some("started" | "ignored")) if frame.is_some() => {}
                (Some("test"), Some(event @ ("ok" | "failed"))) => {
                    let (passed, failed) = frame.as_mut().ok_or(SETUP)?;
                    let name = row["name"]
                        .as_str()
                        .and_then(|n| n.strip_prefix(&prefix))
                        .ok_or(SETUP)?;
                    let outcome = if event == "ok" {
                        *passed += 1;
                        Outcome::Passed
                    } else if row["reason"] == "time limit exceeded" {
                        return Err("timeout");
                    } else if row["stdout"]
                        .as_str()
                        .is_some_and(|text| assertion_panic(text, name, &suite.test_path))
                    {
                        Outcome::AssertionFailure
                    } else {
                        Outcome::OtherFailure
                    };
                    *failed += usize::from(event == "failed");
                    if results
                        .insert(canonical_id(suite, name)?, outcome)
                        .is_some()
                    {
                        return Err(SETUP);
                    }
                }
                (Some("suite"), Some(event @ ("ok" | "failed"))) => {
                    let (passed, failed) = frame.take().ok_or(SETUP)?;
                    if row["passed"] != passed
                        || row["failed"] != failed
                        || (failed == 0) != (event == "ok")
                    {
                        return Err(SETUP);
                    }
                    failures += failed;
                }
                _ => return Err(SETUP),
            }
        }
        if frame.is_some() || (failures == 0) != (self.exit_code == Some(0)) {
            return Err(SETUP);
        }
        if results.is_empty() {
            return Err(ZERO);
        }
        Ok(results)
    }
}

fn assertion_panic(stdout: &str, name: &str, path: &str) -> bool {
    let mut lines = stdout.lines();
    let prefix = format!("thread '{name}' ");
    let location = format!(" panicked at {path}:");
    lines.any(|line| line.starts_with(&prefix) && line.contains(&location))
        && lines.next().is_some_and(|line| {
            line.starts_with("assertion failed:")
                || line.starts_with("assertion `left == right` failed")
                || line.starts_with("assertion `left != right` failed")
        })
}

#[derive(Default, Debug)]
pub struct Evidence {
    pub added: usize,
    pub removed: usize,
    pub base_count: Option<usize>,
    pub head_count: Option<usize>,
    pub targets: BTreeSet<String>,
    pub findings: Vec<(&'static str, String)>,
    pub reruns: u8,
}

impl Evidence {
    pub fn compare(
        &mut self,
        base: &Listing,
        head: &Listing,
        declarations: &Declarations,
        suite: &RustTestSuite,
    ) {
        for (id, ignored) in base {
            if !head.contains_key(id) {
                self.removed += 1;
                let intentional = declarations.intentional_test_removals.iter().any(|r| {
                    r.suite == suite.id && r.test_id == *id && !r.reason.trim().is_empty()
                });
                self.findings.push((
                    if intentional {
                        "intentional_removal"
                    } else {
                        "unapproved_removal"
                    },
                    id.clone(),
                ));
            } else if !ignored && head[id] {
                self.findings.push(("new_ignore", id.clone()));
            }
        }
        for (id, ignored) in head {
            if !base.contains_key(id) {
                self.added += 1;
                if *ignored {
                    self.findings.push(("new_ignore", id.clone()));
                }
            }
        }
    }

    pub fn check_markers(&mut self, base: &str, head: &str) {
        let counts = |text: &str| {
            let compact: String = text.chars().filter(|c| !c.is_whitespace()).collect();
            ["#[ignore", "#[cfg(any())]"].map(|marker| compact.matches(marker).count())
        };
        let [old_ignore, old_skip] = counts(base);
        let [ignore, skip] = counts(head);
        if skip > old_skip
            || (ignore > old_ignore && !self.findings.iter().any(|(k, _)| *k == "new_ignore"))
        {
            self.findings.push(("new_skip_marker", String::new()));
        }
    }

    pub fn check_counts(&mut self, base: &Results, head: &Results) {
        self.base_count = Some(base.len());
        self.head_count = Some(head.len());
        let approved = self
            .findings
            .iter()
            .filter(|(kind, id)| *kind == "intentional_removal" && base.contains_key(id))
            .count();
        if head.len() + approved < base.len() {
            self.findings.push(("executed_count_drop", String::new()));
        }
    }

    pub fn select(
        &mut self,
        declarations: &Declarations,
        suite: &RustTestSuite,
        base: &Listing,
        head: &Listing,
    ) -> Verification<()> {
        if declarations.invalid
            || declarations.intentional_test_removals.iter().any(|r| {
                r.suite != suite.id
                    || r.reason.trim().is_empty()
                    || !base.contains_key(&r.test_id)
                    || head.contains_key(&r.test_id)
            })
        {
            return Err("invalid_declaration");
        }
        for test in &declarations.regression_tests {
            if test.suite != suite.id || test.kind != "regression" {
                return Err("unsupported_declaration");
            }
            if !head.contains_key(&test.test_id) {
                return Err("invalid_declaration");
            }
            self.targets.insert(test.test_id.clone());
        }
        if self.targets.is_empty() {
            return Err("missing_regression_declaration");
        }
        Ok(())
    }

    pub fn check_red(&self, head: &Listing, overlay: &Results) -> Verification<()> {
        if !complete(head, overlay) {
            return Err("missing_targeted_test");
        }
        for id in &self.targets {
            match overlay.get(id) {
                Some(Outcome::Passed) => return Err("passed_at_base"),
                Some(Outcome::OtherFailure) => return Err(SETUP),
                None => return Err("missing_targeted_test"),
                Some(Outcome::AssertionFailure) => {}
            }
        }
        if overlay
            .iter()
            .any(|(id, &status)| status != Outcome::Passed && !self.targets.contains(id))
        {
            return Err("unrelated_base_failure");
        }
        Ok(())
    }

    pub fn check_green(&self, head: &Listing, results: &Results) -> Verification<()> {
        if !complete(head, results) || !self.targets.iter().all(|id| results.contains_key(id)) {
            return Err("missing_targeted_test");
        }
        if results.values().any(|&outcome| outcome != Outcome::Passed) {
            return Err("failed_at_head");
        }
        Ok(())
    }

    pub fn weakened(&self) -> bool {
        self.findings
            .iter()
            .any(|(kind, _)| *kind != "intentional_removal")
    }
}

pub fn complete(list: &Listing, results: &Results) -> bool {
    list.iter()
        .filter(|(_, ignored)| !**ignored)
        .map(|(id, _)| id)
        .eq(results.keys())
}

const HEADING: &str = "### Test Validity & Suite Integrity";

impl Evidence {
    pub fn render(
        &self,
        base: Option<&str>,
        head: &str,
        class: &str,
        verdict: &str,
        reason: &str,
        ms: u64,
    ) -> String {
        let marker = base
            .and_then(|base| {
                format_kv_marker(
                    "test-validity",
                    1,
                    &[
                        ("base", base),
                        ("head", head),
                        ("class", class),
                        ("mode", "advisory"),
                        ("verdict", verdict),
                    ],
                )
                .ok()
            })
            .unwrap_or_default();
        let count = |n: Option<usize>| n.map_or_else(|| "unknown".into(), |n| n.to_string());
        let targets = self
            .targets
            .iter()
            .take(8)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        let mut findings = self
            .findings
            .iter()
            .take(8)
            .map(|(kind, id)| format!("{kind} {id}"))
            .collect::<Vec<_>>()
            .join(", ");
        if self.findings.len() > 8 {
            let _ = write!(findings, " (+{} more)", self.findings.len() - 8);
        }
        format!(
            "{HEADING}\n\n{marker}\n\n\
            | Suite (advisory) | Verdict | Reason | Executed base / head | Head reruns passed | Elapsed |\n\
            | --- | --- | --- | --- | --- | --- |\n\
            | rust-nextest | `{verdict}` | `{reason}` | {} / {} (+{} added, {} removed) | {} | {ms} ms |\n\
            \nRegression targets ({}): `{targets}`. Integrity ({}): `{findings}`. Base `{}`; head `{head}`.",
            count(self.base_count),
            count(self.head_count),
            self.added,
            self.removed,
            self.reruns,
            self.targets.len(),
            self.findings.len(),
            base.unwrap_or("unavailable")
        )
    }
}

/// Replace only the generated block; never interpret an earlier verdict as input.
pub fn refresh_evidence(body: &str, evidence: &str) -> String {
    let lines = strip_non_executable_markdown(body);
    let mut lines = lines.iter();
    if !lines.any(|line| line.text.eq_ignore_ascii_case("## Validation")) {
        return format!("{body}\n\n## Validation\n\n{evidence}\n");
    }
    let mut insert = body.len();
    for line in lines {
        if line.text.starts_with("## ")
            || line.text.starts_with("# ")
            || line.text.starts_with("Closes #")
            || line.text.starts_with("<!-- fabrica:trace ")
        {
            insert = line.span.start;
            break;
        }
        if line.text == HEADING {
            let start = line.span.start;
            let block = &body[start..];
            let mut rows = block.lines();
            if rows
                .nth(4)
                .is_some_and(|s| s.starts_with("| Suite (advisory) |"))
                && rows.next().is_some_and(|s| s.starts_with("| --- |"))
                && rows
                    .next()
                    .is_some_and(|s| s.starts_with("| rust-nextest |"))
                && rows.next() == Some("")
                && let Some(end) = rows
                    .next()
                    .filter(|l| l.starts_with("Regression targets ("))
                && let Some((_, tail)) = block.split_once(end)
            {
                return format!("{}{evidence}{tail}", &body[..start]);
            }
        }
    }
    let prefix = body[..insert].trim_end_matches(['\r', '\n']);
    format!("{prefix}\n\n{evidence}\n\n{}", &body[insert..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacing_evidence_retains_the_gate_and_footer_but_not_stale_proof() {
        let base = "a".repeat(40);
        let render = |head: &str, verdict, reason| {
            Evidence::default().render(Some(&base), head, "bug_fix", verdict, reason, 10)
        };
        let old = render(&"b".repeat(40), "passed", "red_to_green");
        let new = render(&"c".repeat(40), "warning", "missing_regression_declaration");
        let body = "```\n## Validation\n```\n## Validation\n\n- **Runner local gate (`runner_gate`):** ok\n\nCloses #7";
        let updated = refresh_evidence(&refresh_evidence(body, &old), &new);
        assert_eq!(updated, refresh_evidence(body, &new));
        assert!(updated.contains("ok\n\n### Test Validity"));
        assert!(updated.ends_with("Closes #7"));
        assert!(!updated.contains("red_to_green"));
    }

    #[test]
    fn intentional_removals_only_offset_tests_that_actually_ran() {
        let suite = RustTestSuite {
            id: "rust-nextest".into(),
            package: "sample".into(),
            test_path: "tests/check.rs".into(),
        };
        let mut evidence = Evidence::default();
        let removed = |id: &str| Removal {
            test_id: id.into(),
            suite: suite.id.clone(),
            reason: "obsolete behavior".into(),
        };
        let declarations = Declarations {
            intentional_test_removals: vec![removed("ignored"), removed("old")],
            ..Declarations::default()
        };
        let base = Listing::from([
            ("ignored".into(), true),
            ("old".into(), false),
            ("other".into(), false),
        ]);
        evidence.compare(
            &base,
            &Listing::from([("other".into(), false)]),
            &declarations,
            &suite,
        );
        assert!(!evidence.weakened());
        evidence.check_counts(
            &Results::from([
                ("old".into(), Outcome::Passed),
                ("other".into(), Outcome::Passed),
            ]),
            &Results::new(),
        );
        assert!(evidence.weakened());
    }
}
