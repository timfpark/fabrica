use crate::runner::{AgentError, IssueAgentRunner};
use fabrica_core::agent::{AgentIssue, AgentPortError, WorktreeLease};
use fabrica_core::config::{LogLevel, RustTestSuite, TestValidityMode};
use fabrica_core::telemetry::{CommandSource, CorrelationContext, LogRecord, events};
use fabrica_core::test_validity::{
    CommandOutput, Declarations, Evidence, Listing, Outcome, Results, SETUP, Verification, ZERO,
    complete,
};
use serde_json::{Value, json};
use std::path::Path;
use std::time::{Duration, Instant};

struct VerificationRun<'a> {
    runner: &'a IssueAgentRunner,
    corr: &'a CorrelationContext,
    suite: &'a RustTestSuite,
}

impl IssueAgentRunner {
    pub(crate) async fn verify_advisory(
        &self,
        issue: &AgentIssue,
        workdir: &Path,
        corr: &CorrelationContext,
        declarations: &Declarations,
    ) -> Result<Option<String>, AgentError> {
        let config = &self.config.checks.test_validity;
        if config.mode == TestValidityMode::Off {
            return Ok(None);
        }
        let [suite] = &config.suites[..] else {
            return Err(AgentError::FatalConfig(
                "expected one rust-nextest suite".into(),
            ));
        };
        let started = Instant::now();
        let head = corr.head_sha.as_deref().expect("author push has a head");
        let mut pinned = corr.clone();
        pinned.base_sha = self.ports.git.verification_base(head).ok();
        let run = VerificationRun {
            runner: self,
            corr: &pinned,
            suite,
        };
        let trigger = if issue.labels.iter().any(|l| l.eq_ignore_ascii_case("bug")) {
            "label:bug"
        } else if declarations.change_class.as_deref() == Some("bug_fix") {
            "change_class"
        } else if !declarations.regression_tests.is_empty() || declarations.invalid {
            "declaration"
        } else {
            "unsupported"
        };
        let class = if trigger == "unsupported" {
            "unknown"
        } else {
            "bug_fix"
        };
        run.emit(events::TEST_VALIDITY_STARTED, json!({
            "change_class": class, "trigger_source": trigger, "mode": "advisory", "suites": [&suite.id],
        }));
        let mut evidence = Evidence::default();
        let base = pinned.base_sha.as_deref();
        let result = match base {
            None => Err("base_unavailable"),
            Some(_) if trigger == "unsupported" => Err("unsupported_change_class"),
            Some(base) => run.verify(base, head, declarations, &mut evidence).await,
        };
        let (verdict, reason) = match result {
            Ok(()) if evidence.weakened() => ("warning", "suite_weakened"),
            Ok(()) => ("passed", "red_to_green"),
            Err("unsupported_change_class") => ("skipped", "unsupported_change_class"),
            Err(reason) => ("warning", reason),
        };
        let ms = elapsed(started);
        for (kind, id) in &evidence.findings {
            if *kind != "intentional_removal" {
                run.emit(events::TEST_VALIDITY_INTEGRITY_VIOLATION, json!({
                    "suite": suite.id, "kind": kind, "test_id": self.redact(id), "blocking": false,
                }));
            }
        }
        run.emit(
            events::TEST_VALIDITY_COMPLETED,
            json!({
                "change_class": class, "trigger_source": trigger, "mode": "advisory",
                "verdict": verdict, "reason": reason, "duration_ms": ms,
                "base_test_count": evidence.base_count, "head_test_count": evidence.head_count,
                "added_tests_count": evidence.added, "removed_tests_count": evidence.removed,
                "targeted_count": evidence.targets.len(), "reruns_passed": evidence.reruns,
            }),
        );
        if self.ports.git.current_head_sha(workdir)? != head {
            return Err(
                AgentPortError::Git("HEAD moved during advisory verification".into()).into(),
            );
        }
        Ok(Some(self.redact(
            &evidence.render(base, head, class, verdict, reason, ms),
        )))
    }
}

impl VerificationRun<'_> {
    fn emit(&self, name: &'static str, fields: Value) {
        let level = if fields["verdict"] == "warning"
            || name == events::TEST_VALIDITY_INTEGRITY_VIOLATION
        {
            LogLevel::Warn
        } else {
            LogLevel::Info
        };
        let Value::Object(fields) = fields else {
            unreachable!("event fields must be an object")
        };
        self.runner.ports.telemetry.emit(LogRecord::new(
            level,
            name,
            self.corr,
            self.runner.ports.runtime.now_utc(),
            fields,
        ));
    }

    async fn command(&self, tree: &dyn WorktreeLease, list: bool) -> Verification<CommandOutput> {
        let started = Instant::now();
        let timeout = Duration::from_secs(self.runner.config.checks.test_validity.timeout_seconds);
        let output = self
            .runner
            .ports
            .local_checks
            .run_nextest(tree.path(), self.suite, list, timeout)
            .await;
        let code = output.as_ref().ok().and_then(|o| o.exit_code);
        self.emit(
            events::COMMAND_COMPLETED,
            json!({
                "source": CommandSource::TestValidity, "category": "test",
                "command": if list { "cargo nextest list" } else { "cargo nextest run" },
                "duration_ms": elapsed(started), "passed": code == Some(0), "exit_code": code,
            }),
        );
        output.map_err(|_| SETUP)
    }

    async fn list(&self, tree: &dyn WorktreeLease, exists: bool) -> Verification<Listing> {
        if !exists {
            return Ok(Listing::new());
        }
        self.command(tree, true).await?.listing(self.suite)
    }

    async fn execute(&self, tree: &dyn WorktreeLease, list: &Listing) -> Verification<Results> {
        if list.values().all(|ignored| *ignored) {
            return Ok(Results::new());
        }
        match self.command(tree, false).await?.results(self.suite) {
            Err(ZERO) => Ok(Results::new()),
            other => other,
        }
    }

    async fn verify(
        &self,
        base: &str,
        head: &str,
        declarations: &Declarations,
        evidence: &mut Evidence,
    ) -> Verification<()> {
        let git = &self.runner.ports.git;
        let old = git.verification_checkout(base, None).map_err(|_| SETUP)?;
        let new = git.verification_checkout(head, None).map_err(|_| SETUP)?;
        let path = &self.suite.test_path;
        let before = test_source(old.path(), path)?;
        let after = test_source(new.path(), path)?;
        let original = self.list(old.as_ref(), before.is_some()).await?;
        let proposed = self.list(new.as_ref(), after.is_some()).await?;
        evidence.compare(&original, &proposed, declarations, self.suite);
        evidence.check_markers(
            before.as_deref().unwrap_or_default(),
            after.as_deref().unwrap_or_default(),
        );
        let baseline = self.execute(old.as_ref(), &original).await?;
        let green = self.execute(new.as_ref(), &proposed).await?;
        evidence.check_counts(&baseline, &green);
        if baseline.is_empty() && original.values().any(|ignored| !ignored) {
            return Err(ZERO);
        }
        if !complete(&original, &baseline) || baseline.values().any(|&v| v != Outcome::Passed) {
            return Err("baseline_not_green");
        }
        evidence.select(declarations, self.suite, &original, &proposed)?;
        if green.is_empty() {
            return Err(ZERO);
        }
        evidence.check_green(&proposed, &green)?;
        if before == after {
            return Err("unsupported_unchanged_test_file");
        }
        let overlay = git
            .verification_checkout(base, Some((head, path)))
            .map_err(|_| SETUP)?;
        if test_source(overlay.path(), path)? != after {
            return Err(SETUP);
        }
        let red = self
            .command(overlay.as_ref(), false)
            .await?
            .results(self.suite)?;
        evidence.check_red(&proposed, &red)?;
        for _ in 0..self.runner.config.checks.test_validity.flake_reruns {
            let rerun = self
                .command(new.as_ref(), false)
                .await?
                .results(self.suite)?;
            evidence.check_green(&proposed, &rerun).map_err(|reason| {
                if reason == "failed_at_head" {
                    "flaky_at_head"
                } else {
                    reason
                }
            })?;
            evidence.reruns += 1;
        }
        Ok(())
    }
}

fn elapsed(start: Instant) -> u64 {
    u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn test_source(root: &Path, path: &str) -> Verification<Option<String>> {
    let mut file = root.to_owned();
    for component in path.split('/') {
        file.push(component);
        match file.symlink_metadata() {
            Ok(meta) if meta.is_symlink() => return Err("unsupported_symlink"),
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(SETUP),
        }
    }
    std::fs::read_to_string(file).map(Some).map_err(|_| SETUP)
}
