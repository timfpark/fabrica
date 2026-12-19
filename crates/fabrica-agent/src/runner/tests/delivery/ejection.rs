use super::*;
use crate::runner::delivery::QueueCause;
use fabrica_core::convergence::CiFailureClass;
use fabrica_core::delivery::{
    DeliveryCheck, DeliveryEvent, DeliveryEventKind, DeliveryJob, DeliveryPr, DeliveryRun,
    QueueEntry, RequestState,
};
use fabrica_core::marker::{ActorUserType, MarkerActor};

fn group() -> String {
    "d".repeat(40)
}

fn fixture() -> (Arc<FakeGitHub>, IssueAgentRunner, DeliveryPr) {
    let t = target();
    let gh = github();
    let mut runner = runner(&gh, RecordingTelemetry::new());
    runner.config.prompts.budgets.ci_logs_bytes = 128;
    let mut s = gh.0.lock().unwrap();
    let at = Utc.with_ymd_and_hms(2026, 12, 10, 14, 57, 0).unwrap();
    let author = MarkerActor::new("agent-alpha").with_user_type(ActorUserType::User);
    s.pr_conversation_comments.insert(
        t.pr,
        vec![PrConversationComment {
            id: "11".into(),
            author_login: author.login.clone(),
            author_user_type: author.user_type,
            author_association: AuthorAssociation::Member,
            created_at: at,
            body: t
                .checkpoint(DeliveryPhase::Intent)
                .format_comment_line()
                .unwrap(),
        }],
    );
    let prior = DeliveryPr {
        repo: t.repo.clone(),
        created_at: at,
        pr: s.open_prs[0].clone(),
        head_repo: Some(t.repo.clone()),
        base_sha: t.target_sha.clone(),
        merged: None,
        auto_merge: RequestState::Absent,
        queue: RequestState::Active(QueueEntry {
            id: "entry".into(),
            queue_id: Some("Q".into()),
            enqueued_at: at,
            enqueuer: Some(author.clone()),
            state: "AWAITING_CHECKS".into(),
            base_sha: Some(t.target_sha.clone()),
            head_sha: Some(group()),
        }),
        events: vec![DeliveryEvent {
            id: "add".into(),
            at,
            actor: Some(author),
            kind: DeliveryEventKind::Added {
                queue_id: Some("Q".into()),
            },
        }],
    };
    let mut gone = prior.clone();
    gone.queue = RequestState::Absent;
    gone.events.push(DeliveryEvent {
        id: "removed".into(),
        at: at + chrono::Duration::minutes(3),
        actor: Some(MarkerActor::new("github-merge-queue[bot]").with_user_type(ActorUserType::Bot)),
        kind: DeliveryEventKind::Removed {
            queue_id: Some("Q".into()),
            before_sha: Some(group()),
            reason: Some("CI_FAILURE".into()),
        },
    });
    s.delivery_pr = Some(gone);
    s.group_parents = vec![t.target_sha.clone(), t.head_sha];
    for (sha, id, event, conclusion) in [
        (t.target_sha, 1, "push", "success"),
        (group(), 2, "merge_group", "failure"),
    ] {
        let mut check = make_check(id, "build", "completed", Some(conclusion), Some(id + 10));
        check.details_url = Some(format!(
            "https://github.com/{}/actions/runs/{}",
            t.repo,
            id + 10
        ));
        check.app_slug = Some("github-actions".into());
        s.delivery_checks.insert(
            sha,
            vec![DeliveryCheck {
                check,
                suite_id: Some(id + 20),
                app_id: Some(5),
            }],
        );
        s.delivery_runs.insert(
            id + 10,
            DeliveryRun {
                workflow_id: 7,
                suite_id: id + 20,
                attempt: 3,
                event: event.into(),
                branch: if id == 1 {
                    "main"
                } else {
                    "gh-readonly-queue/main/pr-23-x"
                }
                .into(),
                url: format!("https://github.com/{}/actions/runs/{}", t.repo, id + 10),
                conclusion: conclusion.into(),
                jobs: vec![DeliveryJob {
                    id: id + 30,
                    check_id: id,
                    name: "build".into(),
                    conclusion: conclusion.into(),
                }],
            },
        );
        s.workflow_run_attempts.insert(id + 10, 3);
    }
    s.failed_run_logs.insert(
        32,
        format!(
            "{}\nAuthorization: Bearer fixture-value\nlast error",
            "x".repeat(100_000)
        ),
    );
    drop(s);
    (gh, runner, prior)
}

#[tokio::test]
async fn ejection_compares_pinned_jobs_before_budgeting_the_logs() {
    let (gh, runner, prior) = fixture();
    for class in [
        CiFailureClass::PrRegression,
        CiFailureClass::InheritedFromMain,
        CiFailureClass::InfraFlake,
    ] {
        {
            let mut s = gh.0.lock().unwrap();
            if class == CiFailureClass::InheritedFromMain {
                s.delivery_checks.get_mut(&target().target_sha).unwrap()[0]
                    .check
                    .conclusion = Some("failure".into());
                let run = s.delivery_runs.get_mut(&11).unwrap();
                run.conclusion = "failure".into();
                run.jobs[0].conclusion = "failure".into();
            }
            if class == CiFailureClass::InfraFlake {
                s.failed_run_logs
                    .get_mut(&32)
                    .unwrap()
                    .insert_str(0, "lost communication with the server\n");
            }
        }
        let result = runner.trace_queue_ejection(&target(), Some(&prior)).await;
        assert_eq!(result.cause, QueueCause::Ci(class));
        assert_eq!(result.removal_id.as_deref(), Some("removed"));
        assert_eq!(result.group_sha, Some(group()));
        assert_eq!(result.base_sha, Some(target().target_sha));
        assert!(result.logs.len() <= 128 && result.logs.ends_with("last error"));
        assert!(result.logs.contains("[REDACTED]") && !result.logs.contains("fixture-value"));
        let proof = &result.failures[0];
        assert_eq!((proof.run_id, proof.attempt, proof.job_id), (12, 3, 32));
        assert_eq!(proof.base_check_id, 1);
        assert_eq!(proof.check_id, 2);
        assert_eq!(
            (proof.base_run_id, proof.base_attempt, proof.base_job_id),
            (11, 3, 31)
        );
    }
    let s = gh.0.lock().unwrap();
    assert!(s.posted_comments.is_empty() && s.rerun_workflows.is_empty());
    assert_eq!(s.open_prs, [prior.pr]);
}

#[tokio::test]
async fn ejection_compares_the_base_job_not_its_workflow_result() {
    for (base_job, sibling, class) in [
        ("success", "failure", CiFailureClass::PrRegression),
        ("failure", "cancelled", CiFailureClass::InheritedFromMain),
    ] {
        let (gh, runner, prior) = fixture();
        {
            let mut s = gh.0.lock().unwrap();
            s.delivery_checks.get_mut(&target().target_sha).unwrap()[0]
                .check
                .conclusion = Some(base_job.into());
            let run = s.delivery_runs.get_mut(&11).unwrap();
            run.conclusion = sibling.into();
            run.jobs[0].conclusion = base_job.into();
            run.jobs.push(DeliveryJob {
                id: 33,
                check_id: 3,
                name: "lint".into(),
                conclusion: sibling.into(),
            });
        }
        let result = runner.trace_queue_ejection(&target(), Some(&prior)).await;
        assert_eq!(result.cause, QueueCause::Ci(class));
        assert_eq!(result.failures[0].base_job_id, 31);
        assert_eq!(result.failures[0].base_conclusion, base_job);
    }
}

#[tokio::test]
async fn ejection_requires_a_matching_job_for_startup_failure() {
    let (gh, runner, prior) = fixture();
    {
        let mut s = gh.0.lock().unwrap();
        s.delivery_checks.get_mut(&group()).unwrap()[0]
            .check
            .conclusion = Some("startup_failure".into());
        let run = s.delivery_runs.get_mut(&12).unwrap();
        run.conclusion = "startup_failure".into();
        run.jobs[0].conclusion = "startup_failure".into();
    }
    let result = runner.trace_queue_ejection(&target(), Some(&prior)).await;
    assert_eq!(result.cause, QueueCause::Ci(CiFailureClass::InfraFlake));
    gh.0.lock()
        .unwrap()
        .delivery_runs
        .get_mut(&12)
        .unwrap()
        .jobs
        .clear();
    let result = runner.trace_queue_ejection(&target(), Some(&prior)).await;
    assert!(matches!(result.cause, QueueCause::Unknown(_)));
}

#[tokio::test]
async fn ejection_uses_only_the_group_in_the_verified_submission_window() {
    let (gh, runner, mut prior) = fixture();
    {
        let mut s = gh.0.lock().unwrap();
        let gone = s.delivery_pr.as_mut().unwrap();
        let mut earlier = gone.events.clone();
        for event in &mut earlier {
            event.at = gone.events[0].at - chrono::Duration::seconds(1);
            event.id.insert_str(0, "earlier-");
        }
        if let DeliveryEventKind::Removed { before_sha, .. } = &mut earlier[1].kind {
            *before_sha = Some("e".repeat(40));
        }
        prior.events.splice(..0, earlier.clone());
        gone.events.splice(..0, earlier);
        let mut green = s.delivery_checks[&group()].clone();
        green[0].check.conclusion = Some("success".into());
        green[0].check.details_url = Some("https://github.com/example/demo/actions/runs/99".into());
        s.delivery_checks.insert("e".repeat(40), green.clone());
        s.delivery_checks.insert(target().head_sha, green);
    }
    let result = runner.trace_queue_ejection(&target(), Some(&prior)).await;
    assert_eq!(result.cause, QueueCause::Ci(CiFailureClass::PrRegression));
    assert_eq!(result.removal_id.as_deref(), Some("removed"));
    assert_eq!(result.group_sha, Some(group()));
    assert!(result.links.iter().all(|url| !url.ends_with("/99")));
}

#[tokio::test]
async fn ejection_never_substitutes_a_nearby_group_or_another_attempt() {
    for case in [
        "earlier",
        "group",
        "multi",
        "vanished",
        "attempt",
        "event",
        "workflow",
        "missing",
        "actor",
        "queue",
        "window",
        "manual",
        "moved",
        "late",
        "other-job",
        "ambiguous-base",
    ] {
        let (gh, runner, mut prior) = fixture();
        {
            let mut s = gh.0.lock().unwrap();
            let gone = s.delivery_pr.as_mut().unwrap();
            let DeliveryEventKind::Removed {
                before_sha,
                queue_id,
                reason,
            } = &mut gone.events[1].kind
            else {
                unreachable!()
            };
            match case {
                "earlier" => {
                    let events = gone.events.clone();
                    gone.events[0].id = "old-add".into();
                    gone.events[1].id = "old-removal".into();
                    gone.events[1].at = gone.events[0].at;
                    gone.events.extend(events);
                }
                "group" => *before_sha = Some("e".repeat(40)),
                "manual" => *reason = Some("MANUAL".into()),
                "moved" => s.group_parents[0] = "c".repeat(40),
                "late" => {
                    s.delivery_checks.get_mut(&group()).unwrap()[0]
                        .check
                        .completed_at = Some(Utc.with_ymd_and_hms(2026, 12, 10, 15, 1, 0).unwrap());
                }
                "other-job" => s.delivery_runs.get_mut(&12).unwrap().jobs[0].check_id = 13,
                "ambiguous-base" => {
                    let checks = s.delivery_checks.get_mut(&target().target_sha).unwrap();
                    checks.push(checks[0].clone());
                }
                "multi" => s.group_parents.insert(1, "f".repeat(40)),
                "vanished" => s.group_parents.clear(),
                "attempt" => {
                    s.workflow_run_attempts.insert(12, 4);
                }
                "event" => s.delivery_runs.get_mut(&12).unwrap().event = "pull_request".into(),
                "workflow" => s.delivery_runs.get_mut(&11).unwrap().workflow_id = 8,
                "missing" => {
                    s.delivery_runs.remove(&12);
                }
                "actor" => gone.events[0].actor = None,
                "queue" => *queue_id = Some("other".into()),
                "window" => {
                    prior.events[0].at -= chrono::Duration::hours(1);
                    gone.events[0] = prior.events[0].clone();
                }
                _ => unreachable!(),
            }
        }
        let result = runner.trace_queue_ejection(&target(), Some(&prior)).await;
        assert!(
            matches!(result.cause,QueueCause::Unknown(reason) if !reason.is_empty()),
            "{case}: {result:?}"
        );
        assert!(
            result.failures.is_empty() && result.logs.is_empty(),
            "{case}"
        );
        if matches!(case, "missing" | "multi" | "attempt" | "event" | "workflow") {
            assert!(
                result.links.iter().any(|url| url.ends_with("/12")),
                "{case}"
            );
        }
    }
}

#[tokio::test]
async fn ejection_withholds_partial_evidence_for_unmatched_or_mixed_failures() {
    for mixed in [false, true] {
        let (gh, runner, prior) = fixture();
        {
            let mut s = gh.0.lock().unwrap();
            for (sha, run_id, id) in [(group(), 12, 3), (target().target_sha, 11, 4)] {
                s.delivery_runs
                    .get_mut(&run_id)
                    .unwrap()
                    .jobs
                    .push(DeliveryJob {
                        id: id + 30,
                        check_id: id,
                        name: "lint".into(),
                        conclusion: "failure".into(),
                    });
                if !mixed {
                    break;
                }
                let checks = s.delivery_checks.get_mut(&sha).unwrap();
                let mut lint = checks[0].clone();
                lint.check.id = id;
                lint.check.name = "lint".into();
                lint.check.conclusion = Some("failure".into());
                checks.push(lint);
            }
            if mixed {
                s.delivery_runs.get_mut(&11).unwrap().conclusion = "failure".into();
                s.failed_run_logs.insert(33, "lint failed".into());
            }
        }
        let result = runner.trace_queue_ejection(&target(), Some(&prior)).await;
        let reason = if mixed {
            "mixed or inconclusive group failures"
        } else {
            "unmatched failed job on the group attempt"
        };
        assert_eq!(result.cause, QueueCause::Unknown(reason));
        assert!(result.failures.is_empty() && result.logs.is_empty());
        assert_eq!(result.removal_id.as_deref(), Some("removed"));
        assert!(result.links.iter().any(|url| url.ends_with("/12")));
    }
}

#[tokio::test]
async fn ejection_does_not_treat_machine_users_as_human_operators() {
    let (gh, mut runner, prior) = fixture();
    runner.config.agents.trusted_logins = vec!["agent-beta".into()];
    for login in ["agent-alpha", "Agent-Beta"] {
        gh.0.lock().unwrap().delivery_pr.as_mut().unwrap().events[1].actor =
            Some(MarkerActor::new(login).with_user_type(ActorUserType::User));
        let result = runner.trace_queue_ejection(&target(), Some(&prior)).await;
        assert!(matches!(result.cause, QueueCause::Unknown(_)), "{login}");
        assert_eq!(result.removal_id.as_deref(), Some("removed"));
    }
}

#[tokio::test]
async fn ejection_human_stop_and_confirmed_base_conditions_need_no_run() {
    let (gh, runner, prior) = fixture();
    let missing = runner.trace_queue_ejection(&target(), None).await;
    assert!(matches!(missing.cause, QueueCause::Unknown(_)));
    assert_eq!(missing.removal_id.as_deref(), Some("removed"));
    assert!(missing.links.iter().any(|url| url.ends_with("/12")));
    for (reason, mergeable, state, cause) in [
        ("MERGE_CONFLICT", false, "dirty", QueueCause::BaseConflict),
        (
            "UPDATE_REQUIRED",
            true,
            "behind",
            QueueCause::RequiredUpdate,
        ),
        ("BEHIND", true, "behind", QueueCause::RequiredUpdate),
        (
            "BEHIND",
            true,
            "clean",
            QueueCause::Unknown("removal hint not confirmed by live mergeability"),
        ),
        ("CI_FAILURE", true, "clean", QueueCause::HumanDequeue),
    ] {
        {
            let mut s = gh.0.lock().unwrap();
            s.pr_mergeable
                .insert(23, (Some(mergeable), Some(state.into()), None));
            let event = &mut s.delivery_pr.as_mut().unwrap().events[1];
            if cause == QueueCause::HumanDequeue {
                event.actor =
                    Some(MarkerActor::new("operator").with_user_type(ActorUserType::User));
            }
            event.kind = DeliveryEventKind::Removed {
                queue_id: Some("Q".into()),
                before_sha: None,
                reason: Some(reason.into()),
            };
        }
        let result = runner.trace_queue_ejection(&target(), Some(&prior)).await;
        assert_eq!(result.cause, cause);
        assert_eq!(result.removal_id.as_deref(), Some("removed"));
        let confirmed = matches!(cause, QueueCause::BaseConflict | QueueCause::RequiredUpdate);
        assert_eq!(result.base_sha, confirmed.then(|| prior.base_sha.clone()));
    }
}
