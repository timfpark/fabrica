use super::*;
use crate::config::{FabricaConfig, LogLevel, RepositoryVisibility, SecuritySeverity};
use crate::marker::{
    MarkerActor, MarkerSurface, MarkerVerificationContext, format_finding_markers,
    verify_finding_markers,
};
use crate::secret::SecretRedactor;
use crate::telemetry::{
    CorrelationContext, DeduplicationReason, FindingCap, FindingTarget, SecurityReviewEvent,
    SecurityReviewSink, SecurityReviewSkip, VerificationCounts,
};
use crate::topology::TopologyEventUnit;
use chrono::TimeDelta;
use serde_json::json;
use uuid::Uuid;

fn watermark() -> WorkflowWatermark {
    serde_json::from_value(json!({
        "schema_version": 1, "workflow": "security_review",
        "last_audited_sha": "a".repeat(40), "last_audited_tag": "v1.2.3",
        "last_completed_at": "2026-01-01T01:00:00Z", "last_attempt_at": "2026-01-01T00:00:00Z",
        "subsystem_cursor": 2, "last_run_id": "run-1", "last_agent": "worker"
    }))
    .unwrap()
}

#[test]
fn watermark_is_a_closed_versioned_cursor() {
    let mut payload = serde_json::to_value(watermark()).unwrap();
    assert_eq!(payload.as_object().unwrap().len(), 9);
    payload["findings_filed_count"] = json!(1);
    assert!(serde_json::from_value::<WorkflowWatermark>(payload.clone()).is_err());
    payload
        .as_object_mut()
        .unwrap()
        .remove("findings_filed_count");
    payload["schema_version"] = json!(2);
    assert!(serde_json::from_value::<WorkflowWatermark>(payload).is_err());
}

#[test]
fn first_attempt_survives_a_store_round_trip_without_claiming_completion() {
    use std::task::{Context, Poll, Waker};

    struct Snapshot(VersionedWatermark);
    impl WorkflowWatermarkStore for Snapshot {
        fn read<'a>(
            &'a self,
            _: &'a str,
            workflow: &'a WorkflowId,
        ) -> BoxFuture<'a, Result<Option<VersionedWatermark>, WatermarkError>> {
            Box::pin(
                async move { Ok((&self.0.watermark.workflow == workflow).then(|| self.0.clone())) },
            )
        }

        fn write<'a>(
            &'a self,
            _: &'a str,
            workflow: &'a WorkflowId,
            expected_version: Option<&'a str>,
            mark: &'a WorkflowWatermark,
        ) -> BoxFuture<'a, Result<String, WatermarkError>> {
            Box::pin(async move {
                if &mark.workflow != workflow {
                    return Err(WatermarkError::Invalid);
                }
                if expected_version != Some(self.0.version.as_str()) {
                    return Err(WatermarkError::Conflict);
                }
                Ok("next".into())
            })
        }
    }

    let workflow = WorkflowId::security_review();
    let now = DateTime::UNIX_EPOCH;
    let initial =
        WorkflowWatermark::first_attempt(workflow.clone(), now, "run-1".into(), "worker".into());
    let store: &dyn WorkflowWatermarkStore = &Snapshot(VersionedWatermark {
        version: "initial".into(),
        watermark: serde_json::from_value(serde_json::to_value(initial).unwrap()).unwrap(),
    });
    let mut cx = Context::from_waker(Waker::noop());
    let Poll::Ready(Ok(Some(snapshot))) =
        store.read("owner/repo", &workflow).as_mut().poll(&mut cx)
    else {
        panic!("expected initial snapshot")
    };
    let cfg = SecurityReviewConfig {
        enabled: true,
        ..Default::default()
    };
    let due = |hours| {
        should_run_security_review(
            &cfg,
            Some(&snapshot.watermark),
            now + TimeDelta::hours(hours),
            0,
            None,
        )
        .unwrap()
    };
    assert_eq!(due(23), None);
    assert_eq!(due(24), Some(SecurityReviewTrigger::Interval));
    let mut retry = snapshot.watermark;
    retry.last_attempt_at = now + TimeDelta::hours(24);
    assert!(matches!(
        store
            .write("owner/repo", &workflow, Some(&snapshot.version), &retry)
            .as_mut()
            .poll(&mut cx),
        Poll::Ready(Ok(_))
    ));
    assert!(matches!(
        store
            .write("owner/repo", &workflow, None, &retry)
            .as_mut()
            .poll(&mut cx),
        Poll::Ready(Err(WatermarkError::Conflict))
    ));
}

#[test]
fn every_automatic_trigger_respects_attempts_and_commit_delta_also_checks_completion() {
    use SecurityReviewTrigger::{CommitDelta, Interval, ReleaseTag};
    let mut cfg = SecurityReviewConfig::default();
    let mut mark = watermark();
    let start = mark.last_attempt_at;
    let due = |cfg: &SecurityReviewConfig,
               mark: Option<&WorkflowWatermark>,
               hours,
               commits,
               tag: Option<&str>| {
        should_run_security_review(cfg, mark, start + TimeDelta::hours(hours), commits, tag)
            .unwrap()
    };
    assert_eq!(due(&cfg, None, 0, 0, None), None);
    cfg.enabled = true;
    assert_eq!(due(&cfg, None, 0, 0, None), Some(Interval));
    assert_eq!(due(&cfg, Some(&mark), 168, 24, None), None);
    assert_eq!(due(&cfg, Some(&mark), 169, 24, None), Some(Interval));
    assert_eq!(due(&cfg, Some(&mark), 24, 25, None), None);
    assert_eq!(due(&cfg, Some(&mark), 25, 25, None), Some(CommitDelta));
    cfg.schedule.on_release_tag = true;
    for tag in ["v1.2.3", "v01.2.4", "v1.2.4-rc.1", "latest"] {
        assert_eq!(due(&cfg, Some(&mark), 24, 0, Some(tag)), None);
    }
    assert_eq!(
        due(&cfg, Some(&mark), 24, 0, Some("v1.2.4")),
        Some(ReleaseTag)
    );
    mark.last_attempt_at = start + TimeDelta::hours(200);
    assert_eq!(due(&cfg, Some(&mark), 223, 25, Some("v1.2.4")), None);
    cfg.schedule.interval_hours = None;
    assert_eq!(due(&cfg, None, 224, 100, None), None);
    assert_eq!(due(&cfg, Some(&mark), 224, 0, None), None);
    cfg.schedule.release_tag_pattern = "^release-.*$".into();
    assert_eq!(due(&cfg, Some(&mark), 224, 0, Some("release-2.0")), None);
    assert_eq!(
        due(&cfg, Some(&mark), 224, 0, Some("release-2.0.0-rc.1")),
        Some(ReleaseTag)
    );
}

#[test]
fn fingerprint_uses_only_validated_tokens_or_the_actual_declaration() {
    let source = "fn   example() {\n  example_suffix();\n  example();\n}";
    let location = FindingLocation {
        path: "./src\\example.rs",
        source,
        start_line: 3,
        end_line: 3,
        declaration_line: 1,
        symbol: Some(" src/example.rs::example "),
    };
    assert_eq!(
        location.fingerprint("injection").unwrap(),
        "23dad508935edfd3"
    );
    let unmatched = FindingLocation {
        start_line: 2,
        end_line: 2,
        ..location
    };
    assert_eq!(unmatched.canonical_symbol().unwrap(), "fn example() {");
    let shifted = FindingLocation {
        source: "\nfn example() {\n  example_suffix();\n}",
        declaration_line: 2,
        symbol: None,
        ..location
    };
    assert_eq!(
        unmatched.fingerprint("injection"),
        shifted.fingerprint("injection")
    );
    for bad in [
        FindingLocation {
            start_line: 0,
            ..location
        },
        FindingLocation {
            end_line: 2,
            ..location
        },
        FindingLocation {
            end_line: 5,
            ..location
        },
        FindingLocation {
            path: "../file",
            ..location
        },
    ] {
        assert!(bad.fingerprint("injection").is_err());
    }
}

#[test]
fn finding_footer_requires_matching_scope_and_trusted_issue_author() {
    let fp = "23dad508935edfd3";
    let footer = format_finding_markers(fp, "injection", SecuritySeverity::High).unwrap();
    let mut cfg = FabricaConfig::default();
    cfg.agents.trusted_logins.push("peer[bot]".into());
    let policy = cfg.trusted_actor_policy("worker");
    let check = |body: &str, login: &str, expected: &str| {
        let actor = MarkerActor::new(login);
        verify_finding_markers(
            body,
            MarkerSurface::IssueBody,
            MarkerVerificationContext::for_issue_body(&actor, 42),
            &policy,
            expected,
        )
    };
    assert_eq!(check(&footer, "peer[bot]", fp).markers.len(), 2);
    assert_eq!(
        check(&format!("~~~\n{footer}\n~~~"), "worker", fp).markers,
        []
    );
    for result in [
        check(&footer, "other[bot]", fp),
        check(&footer, "worker", "aabbccddeeff0011"),
        check(&footer.replace("security_review", "other"), "worker", fp),
    ] {
        assert_eq!(result.markers, []);
        assert_ne!(result.rejections, []);
    }
}

#[test]
fn skipped_security_review_does_not_create_a_workflow_unit() {
    let record = SecurityReviewEvent::Skipped {
        reason_code: SecurityReviewSkip::NotDue,
    }
    .record(
        &CorrelationContext::default(),
        Uuid::nil(),
        DateTime::UNIX_EPOCH,
        SecurityReviewSink::AuthenticatedPrivate,
        &SecretRedactor::new(),
    );
    assert_eq!(record.fields["reason_code"], "not_due");
    assert!(!record.fields.contains_key("workflow_run_id"));
    assert!(TopologyEventUnit::from_record(&record).is_none());
}

#[test]
fn console_omits_finding_identity_without_losing_workflow_correlation() {
    let ctx = CorrelationContext {
        issue_number: Some(12),
        pr_number: Some(34),
        ..Default::default()
    };
    let event = SecurityReviewEvent::FindingFiled {
        target_kind: FindingTarget::AdvisoryDraft,
        fingerprint: "23dad508935edfd3",
        category: "injection",
        severity: SecuritySeverity::High,
        target_ref: "private-ref",
    };
    let record = |sink| {
        event.record(
            &ctx,
            Uuid::nil(),
            DateTime::UNIX_EPOCH,
            sink,
            &SecretRedactor::new(),
        )
    };
    let public = record(SecurityReviewSink::console(
        RepositoryVisibility::Public,
        &SecurityReviewConfig::default(),
    ));
    let private = record(SecurityReviewSink::AuthenticatedPrivate);
    assert_eq!(public.event, "security_review.finding_filed");
    assert_eq!(public.workflow.as_str(), "security_review");
    assert_eq!(public.fields["workflow_run_id"], Uuid::nil().to_string());
    assert_eq!(public.fields["target_kind"], "advisory_draft");
    assert!(public.issue_number.is_none() && public.pr_number.is_none());
    for key in ["fingerprint", "category", "severity", "target_ref"] {
        assert!(!public.fields.contains_key(key));
        assert!(private.fields.contains_key(key));
    }
    let fingerprint = "23dad508935edfd3";
    for event in [
        SecurityReviewEvent::FindingDeduplicated {
            reason_code: DeduplicationReason::ExistingAdvisory,
            fingerprint,
        },
        SecurityReviewEvent::FindingRateLimited {
            cap_kind: FindingCap::MaxOpenFindings,
            fingerprint,
            severity: SecuritySeverity::Critical,
        },
        SecurityReviewEvent::FilingBlocked {
            fingerprint,
            severity: SecuritySeverity::Critical,
        },
    ] {
        let record = event.record(
            &ctx,
            Uuid::nil(),
            DateTime::UNIX_EPOCH,
            SecurityReviewSink::console(
                RepositoryVisibility::Public,
                &SecurityReviewConfig::default(),
            ),
            &SecretRedactor::new(),
        );
        let line = serde_json::to_string(&record).unwrap();
        assert!(!line.contains(fingerprint) && !line.contains("critical"));
    }
}

#[test]
fn precision_excludes_uncertain_verdicts_and_is_null_without_decisions() {
    let verify = |counts| {
        SecurityReviewEvent::VerifyCompleted {
            counts,
            duration_ms: 123,
            ai_credits: Some(0.5),
        }
        .record(
            &CorrelationContext::default(),
            Uuid::nil(),
            DateTime::UNIX_EPOCH,
            SecurityReviewSink::AuthenticatedPrivate,
            &SecretRedactor::new(),
        )
    };
    let uncertain = VerificationCounts {
        uncertain_count: 2,
        ..Default::default()
    };
    assert_eq!(
        verify(uncertain).fields.get("verification_precision"),
        Some(&json!(null))
    );
    let record = verify(VerificationCounts {
        confirmed_count: 2,
        false_positive_count: 1,
        downgraded_count: 1,
        ..uncertain
    });
    assert_eq!(record.level, LogLevel::Info);
    assert_eq!(record.stage.unwrap().as_str(), "security_verify");
    assert_eq!(record.fields["verified_count"], 6);
    assert_eq!(record.fields["verification_precision"], 0.5);
}
