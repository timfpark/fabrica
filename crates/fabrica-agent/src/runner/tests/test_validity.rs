use super::*;
use fabrica_core::output::parse_and_validate_stage_output;
use fabrica_core::test_validity::CommandOutput;

type Report = (bool, CommandOutput);

#[tokio::test]
async fn live_nextest_proves_the_regression_or_reports_a_missing_tool() {
    let git = FakeGitWorkspace::new();
    let mut runner = suggestion_runner(
        FakeGitHub::new(FakeGitHubState::default()),
        git.clone(),
        FakeStageRunner::new(vec![]),
        FakeLocalChecks::new(vec![]),
        RecordingTelemetry::new(),
    );
    let (_tx, rx) = tokio::sync::watch::channel(false);
    runner.ports.local_checks = Arc::new(crate::local_check::SystemLocalCheckRunner::new(
        runner.ports.redactor.clone(),
        rx,
    ));
    runner.config.checks.test_validity.mode = fabrica_core::config::TestValidityMode::Advisory;
    runner
        .config
        .checks
        .test_validity
        .suites
        .push(fabrica_core::config::RustTestSuite {
            id: "rust-nextest".into(),
            package: "sample".into(),
            test_path: "tests/regression.rs".into(),
        });
    let mut corr = runner.issue_corr(11, Some(Stage::Implementation));
    corr.head_sha = Some("b".repeat(40));
    let declarations = serde_json::from_value(json!({"regression_tests":[{"suite":"rust-nextest","test_id":"sample::regression/regression","kind":"regression"}]})).unwrap();
    let body = runner
        .verify_advisory(
            &base_issue(11, &[], &["bug"]),
            Path::new("."),
            &corr,
            &declarations,
        )
        .await
        .unwrap()
        .unwrap();
    match std::process::Command::new("cargo-nextest")
        .args(["nextest", "--version"])
        .output()
    {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            assert!(body.contains("setup_or_infra_error"), "{body}");
            assert!(!body.contains("verdict=passed"));
        }
        _ => assert!(body.contains("red_to_green"), "{body}"),
    }
}

fn report(list: bool, code: i32, stdout: String) -> Report {
    (
        list,
        CommandOutput {
            stdout,
            exit_code: Some(code),
            timed_out: false,
        },
    )
}

fn listing(tests: &[(&str, bool)]) -> Report {
    let cases: Map<_, _> = tests
        .iter()
        .map(|(name, ignored)| (name.to_string(), json!({"ignored":ignored})))
        .collect();
    report(true, 0, json!({
        "test-count": cases.len(), "rust-suites": {"sample::regression": {
            "binary-id":"sample::regression", "kind":"test", "status":"listed", "testcases":cases
        }}
    }).to_string())
}

fn run(names: &[&str], failure: Option<&str>) -> Report {
    let mut rows = vec![json!({"type":"suite","event":"started","test_count":names.len()})];
    for name in names {
        let id = format!("sample::regression${name}");
        rows.push(json!({"type":"test","event":"started","name":id}));
        if *name == "regression"
            && let Some(message) = failure
        {
            rows.push(json!({"type":"test","event":"failed","name":id,
                "stdout":format!("thread 'regression' (42) panicked at tests/regression.rs:3:5:\n{message}\n")}));
        } else {
            rows.push(json!({"type":"test","event":"ok","name":id}));
        }
    }
    let failed = usize::from(failure.is_some());
    rows.push(
        json!({"type":"suite","event": if failed == 1 {"failed"} else {"ok"},
        "passed": names.len()-failed, "failed":failed}),
    );
    report(
        false,
        if failed == 1 { 100 } else { 0 },
        rows.iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

fn red() -> Report {
    run(&["regression"], Some("assertion `left == right` failed"))
}

fn green() -> Report {
    run(&["regression"], None)
}

async fn publish(reports: Vec<Report>, declare: bool, reason: &str) -> String {
    let github = FakeGitHub::new(FakeGitHubState {
        issues: HashMap::from([(11, base_issue(11, &["agent-alpha"], &["bug"]))]),
        ..Default::default()
    });
    let git = FakeGitWorkspace::new();
    *git.refreshed_config_yaml.lock().unwrap() = Some(
        "version: 1\nchecks:\n  test_validity:\n    mode: advisory\n    suites: [{id: rust-nextest, package: sample, test_path: tests/regression.rs}]".into()
    );
    let stages = ready_and_impl_stage_runner();
    let mut implementation = stages.queue.lock().unwrap().pop_back().unwrap();
    stages.queue.lock().unwrap().push_back(Box::new(move |cfg, req, budget| {
        assert!(req.rendered_prompt.contains("sample::regression/"));
        let mut result = implementation(cfg, req, budget)?;
        if declare {
            result.parsed_output = Some(parse_and_validate_stage_output(Stage::Implementation,
                r#"<!-- fabrica:output:start -->
{"schema_version":1,"stage":"implementation","summary":"Fixed","status":"completed","commit_summary":"fix: sample","pr_title":"fix: sample","pr_summary_bullets":["Fixed"],"regression_tests":[{"suite":"rust-nextest","test_id":"sample::regression/regression","kind":"regression"}]}
<!-- fabrica:output:end -->"#, &OutputValidationContext::default()).unwrap());
        }
        Ok(result)
    }));
    let checks = FakeLocalChecks::new(vec![gate_result(true, 0, "ok")]);
    let commands = reports.len();
    *checks.nextest.lock().unwrap() = reports.into();
    let telemetry = RecordingTelemetry::new();
    let mut runner = suggestion_runner(
        github.clone(),
        git.clone(),
        stages,
        checks.clone(),
        telemetry.clone(),
    );
    assert!(matches!(
        Box::pin(runner.run_once()).await.unwrap(),
        CycleOutcome::PrOpened { .. }
    ));
    assert_eq!(git.live_worktree_count(), 0);
    assert_eq!(checks.calls.lock().unwrap().len(), 1);
    assert!(checks.nextest.lock().unwrap().is_empty());
    let body = github.0.lock().unwrap().created_prs[0].1.clone();
    let passed = reason == "red_to_green";
    assert!(
        body.contains(&format!("base={} head={}", "a".repeat(40), "b".repeat(40))),
        "{body}"
    );
    assert_eq!(body.contains("verdict=passed"), passed, "{body}");
    assert!(body.contains(reason), "{body}");
    let records = telemetry.events();
    let completed = records
        .iter()
        .find(|r| r.event == events::TEST_VALIDITY_COMPLETED)
        .unwrap();
    assert_eq!(completed.fields["reason"], reason);
    assert!(completed.fields["duration_ms"].is_u64());
    let rows = records
        .iter()
        .filter(|r| r.event == events::COMMAND_COMPLETED && r.fields["source"] == "test_validity")
        .collect::<Vec<_>>();
    assert_eq!(rows.len(), commands);
    assert!(
        rows.iter()
            .all(|r| fabrica_core::telemetry_api::project_execution_baseline(r).is_none())
    );
    body
}

#[tokio::test]
async fn only_a_real_assertion_and_consecutive_head_passes_are_proof() {
    let mut timeout = report(false, 1, String::new());
    timeout.1.timed_out = true;
    for (reason, mut runs) in [
        ("red_to_green", vec![red(), green()]),
        ("passed_at_base", vec![green()]),
        ("flaky_at_head", vec![red(), red()]),
        ("vacuous_zero_executed", vec![run(&[], None)]),
        ("compile_error", vec![report(false, 101, String::new())]),
        ("timeout", vec![timeout]),
        (
            "setup_or_infra_error",
            vec![run(&["regression"], Some("fixture unavailable"))],
        ),
        ("invalid_declaration", vec![]),
        ("missing_regression_declaration", vec![]),
    ] {
        let mut reports = vec![
            listing(&[]),
            listing(&[(
                if reason == "invalid_declaration" {
                    "unrelated"
                } else {
                    "regression"
                },
                false,
            )]),
            green(),
        ];
        reports.append(&mut runs);
        publish(reports, reason != "missing_regression_declaration", reason).await;
    }
}

#[tokio::test]
async fn weakened_suite_is_reported_even_when_declared_test_is_red_then_green() {
    // An ignored test can cause nextest to flush an extra suite frame.
    let mut mixed = green();
    mixed.1.stdout.insert_str(0, "{\"type\":\"suite\",\"event\":\"started\",\"test_count\":2}\n{\"type\":\"suite\",\"event\":\"ok\",\"passed\":0,\"failed\":0,\"ignored\":1}\n");
    let reports = vec![
        listing(&[("deleted", false), ("old", false)]),
        listing(&[("regression", false), ("old", true)]),
        run(&["deleted", "old"], None),
        mixed,
        red(),
        green(),
    ];
    let body = publish(reports, true, "suite_weakened").await;
    for finding in [
        "unapproved_removal sample::regression/deleted",
        "new_ignore sample::regression/old",
        "executed_count_drop",
    ] {
        assert!(body.contains(finding), "{body}");
    }
}
