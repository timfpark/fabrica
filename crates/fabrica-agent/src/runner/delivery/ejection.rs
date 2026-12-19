//! Read-only ADR 0023 diagnosis. No result authorizes a retry or a write.

use super::IssueAgentRunner;
use fabrica_core::attempt::is_valid_sha40;
use fabrica_core::convergence::{
    CiCheckKind, CiFailureClass, classify_ci_failure, is_check_completed,
    is_check_passing_conclusion, is_fabrica_managed_check,
};
use fabrica_core::delivery::{
    DeliveryCheck, DeliveryEvent, DeliveryEventKind, DeliveryJob, DeliveryPr, DeliveryRun,
    NativeFields, RequestState,
};
use fabrica_core::marker::ActorUserType;
use fabrica_core::marker::delivery::{
    DeliveryOperation, DeliveryPhase, DeliveryRecord, DeliveryTarget,
};
use fabrica_core::prompt::{FailedJobLog, format_ci_logs_with_budget};
use std::collections::BTreeMap;

#[derive(Debug, PartialEq, Eq)]
pub enum QueueCause {
    HumanDequeue,
    BaseConflict,
    RequiredUpdate,
    Ci(CiFailureClass),
    Unknown(&'static str),
}

#[derive(Debug)]
pub struct QueueFailure {
    pub check_id: u64,
    pub run_id: u64,
    pub attempt: u32,
    pub job_id: u64,
    pub workflow_id: u64,
    pub base_check_id: u64,
    pub base_run_id: u64,
    pub base_attempt: u32,
    pub base_job_id: u64,
    pub base_conclusion: String,
    pub name: String,
}

#[derive(Debug)]
pub struct QueueEjection {
    pub cause: QueueCause,
    pub removal_id: Option<String>,
    pub group_sha: Option<String>,
    pub base_sha: Option<String>,
    pub links: Vec<String>,
    pub failures: Vec<QueueFailure>,
    /// Escaped, budgeted prompt context, never an input to attribution.
    pub logs: String,
}

type Evidence<T> = Result<T, &'static str>;

impl IssueAgentRunner {
    /// `observed` is the earlier `delivery_pr(All)` snapshot while the entry was active.
    /// A comment's diagnostic fields cannot stand in for a lost observation.
    pub async fn trace_queue_ejection(
        &self,
        target: &DeliveryTarget,
        observed: Option<&DeliveryPr>,
    ) -> QueueEjection {
        let mut trace = QueueEjection {
            cause: QueueCause::Unknown("queue submission not verified"),
            removal_id: None,
            group_sha: None,
            base_sha: None,
            links: Vec::new(),
            failures: Vec::new(),
            logs: String::new(),
        };
        trace.cause = self
            .trace_removal(target, observed, &mut trace)
            .await
            .unwrap_or_else(QueueCause::Unknown);
        trace.links.sort();
        trace.links.dedup();
        trace
    }

    async fn trace_removal(
        &self,
        target: &DeliveryTarget,
        observed: Option<&DeliveryPr>,
        trace: &mut QueueEjection,
    ) -> Evidence<QueueCause> {
        let github = &self.ports.github;
        let record = self
            .read_delivery(target)
            .await
            .map_err(|_| "could not verify delivery history")?
            .record
            .filter(|r| {
                target.operation == DeliveryOperation::MergeQueue
                    && matches!(
                        r.checkpoint.phase,
                        DeliveryPhase::Intent | DeliveryPhase::Accepted
                    )
            })
            .ok_or("missing active queue intent")?;
        let live = github
            .delivery_pr(&target.repo, target.pr, NativeFields::All)
            .await
            .map_err(|_| "queue history unavailable or incomplete")?;
        let matches_pr = |snapshot: &DeliveryPr| {
            snapshot.repo == target.repo
                && snapshot.pr.number == target.pr
                && snapshot.pr.head_sha == target.head_sha
                && snapshot.pr.is_authored_by(&self.ctx.agent_login)
                && !snapshot.pr.is_fork
                && snapshot.pr.base_ref == self.ctx.default_branch
                && snapshot.pr.state.eq_ignore_ascii_case("open")
                && snapshot.merged.is_none()
                && snapshot.auto_merge == RequestState::Absent
        };
        if !matches_pr(&live) || live.queue != RequestState::Absent {
            return Err("PR changed or queue absence is unconfirmed");
        }
        let (added, removed) = submission(&live, &record, self.config.polling.ci_timeout_seconds)?;
        trace.removal_id = Some(removed.id.clone());
        let actor = removed.actor.as_ref().ok_or("unidentified removal actor")?;
        if actor.is_explicit_non_bot_user()
            && !self
                .config
                .trusted_actor_policy(&self.ctx.agent_login)
                .is_in_trusted_pool(&actor.login)
        {
            return Ok(QueueCause::HumanDequeue);
        }
        if actor.user_type != Some(ActorUserType::Bot)
            || !actor.login.eq_ignore_ascii_case("github-merge-queue[bot]")
        {
            return Err("removal is not attributable to GitHub's merge queue");
        }
        let DeliveryEventKind::Removed {
            queue_id,
            before_sha,
            reason,
        } = &removed.kind
        else {
            return Err("missing removal");
        };
        // Even if the entry vanished, preserve links from the removal's exact
        // candidate. They do not establish that it contained this PR.
        let candidate = before_sha.as_deref().filter(|sha| {
            is_valid_sha40(sha) && *sha != target.head_sha && *sha != target.target_sha
        });
        let checks = match candidate {
            Some(sha) => self.queue_checks(sha, trace).await,
            None => Err("missing candidate checks"),
        };
        let prior = observed
            .filter(|pr| {
                matches_pr(pr)
                    && pr.pr.node_id == live.pr.node_id
                    && live.events.starts_with(&pr.events)
                    && pr.events.last() == Some(added)
            })
            .ok_or("no matching active entry observation for this submission")?;
        let RequestState::Active(entry) = &prior.queue else {
            return Err("queue entry not observed");
        };
        let checkpoint = &record.checkpoint;
        if entry.queue_id != *queue_id
            || entry.enqueuer != added.actor
            || entry.enqueued_at != added.at
            || checkpoint
                .queue_entry_id
                .as_ref()
                .is_some_and(|id| id != &entry.id)
            || checkpoint
                .group_sha
                .as_ref()
                .is_some_and(|sha| Some(sha) != entry.head_sha.as_ref())
            || before_sha
                .as_ref()
                .zip(entry.head_sha.as_ref())
                .is_some_and(|(a, b)| a != b)
        {
            return Err("queue entry or group changed between admission and removal");
        }

        let hint = reason
            .as_deref()
            .unwrap_or_default()
            .trim()
            .to_ascii_uppercase();
        if matches!(
            hint.as_str(),
            "MERGE_CONFLICT" | "CONFLICT" | "UPDATE_REQUIRED" | "BEHIND"
        ) {
            let detail = github
                .get_pr_uncached(&target.repo, target.pr)
                .await
                .map_err(|_| "live mergeability unavailable")?;
            if detail.pr.head_sha != target.head_sha
                || detail.pr.base_ref != live.pr.base_ref
                || detail.pr.number != target.pr
                || !detail.pr.state.eq_ignore_ascii_case("open")
            {
                return Err("PR changed during mergeability check");
            }
            let state = detail
                .mergeable_state
                .as_deref()
                .unwrap_or_default()
                .to_ascii_lowercase();
            if github
                .delivery_pr(&target.repo, target.pr, NativeFields::All)
                .await
                .map_err(|_| "could not reverify target after mergeability check")?
                != live
            {
                return Err("queue or base changed during mergeability check");
            }
            let cause = match (hint.as_str(), detail.mergeable, state.as_str()) {
                ("MERGE_CONFLICT" | "CONFLICT", Some(false), "dirty" | "conflicting") => {
                    QueueCause::BaseConflict
                }
                ("UPDATE_REQUIRED" | "BEHIND", Some(true), "behind") => QueueCause::RequiredUpdate,
                _ => return Err("removal hint not confirmed by live mergeability"),
            };
            trace.base_sha = Some(live.base_sha);
            return Ok(cause);
        }
        if !matches!(
            hint.as_str(),
            "CI_FAILURE"
                | "CHECKS_FAILED"
                | "CHECK_FAILURE"
                | "FAILED_CHECKS"
                | "CI FAILED"
                | "CHECKS FAILED"
        ) {
            return Err("removal reason does not corroborate a CI ejection");
        }
        let group = candidate
            .filter(|sha| entry.head_sha.as_deref() == Some(*sha))
            .ok_or("removal does not identify the observed group commit")?;
        trace.group_sha = Some(group.into());
        let checks = checks?;
        let base = &target.target_sha;
        if entry.base_sha.as_ref() != Some(base) || prior.base_sha != *base {
            return Err("entry base differs from the pinned submission base");
        }
        let commit = github
            .delivery_branch(&target.repo, &live.pr.base_ref, group)
            .await
            .map_err(|_| "group commit unavailable; membership cannot be reconstructed")?;
        // A chain of synthetic first parents can include earlier PRs. Only a direct
        // two-parent combination isolates this head against the submitted base.
        if !matches!(commit.parents.as_slice(), [first, second] if first == base && second == &target.head_sha)
        {
            return Err("ambiguous group membership or base; cannot isolate this PR");
        }
        trace.base_sha = Some(base.clone());
        let baseline = self.queue_checks(base, trace).await?;
        self.compare_queue_checks(&checks, &baseline, added, removed, trace)
            .await
    }

    async fn queue_checks(
        &self,
        sha: &str,
        trace: &mut QueueEjection,
    ) -> Evidence<Vec<DeliveryCheck>> {
        let mut checks = self
            .ports
            .github
            .delivery_checks(
                &self.ctx.repo,
                sha,
                self.config.checks.include_commit_statuses,
            )
            .await
            .map_err(|_| "incomplete or mismatched checks on pinned SHA")?;
        checks.retain(|c| !is_fabrica_managed_check(&c.check));
        for c in &checks {
            if let Some(link) = &c.check.details_url {
                trace.links.push(self.redact(link));
            }
        }
        Ok(checks)
    }

    async fn compare_queue_checks(
        &self,
        checks: &[DeliveryCheck],
        baseline: &[DeliveryCheck],
        added: &DeliveryEvent,
        removed: &DeliveryEvent,
        trace: &mut QueueEjection,
    ) -> Evidence<QueueCause> {
        let github = &self.ports.github;
        let repo = &self.ctx.repo;
        let mut failures = Vec::new();
        let mut logs = Vec::new();
        let mut runs = BTreeMap::new();
        let mut classification = None;
        let group = trace.group_sha.as_deref().ok_or("missing group SHA")?;
        let base = trace.base_sha.as_deref().ok_or("missing base SHA")?;
        for failed in checks {
            let check = &failed.check;
            if !is_check_completed(check) || check.conclusion.is_none() {
                return Err("incomplete group checks");
            }
            if is_check_passing_conclusion(check.conclusion.as_deref()) {
                continue;
            }
            if check.kind != CiCheckKind::CheckRun
                || !matches!(
                    check.conclusion.as_deref(),
                    Some("failure" | "startup_failure")
                )
                || check
                    .started_at
                    .zip(check.completed_at)
                    .is_none_or(|(start, end)| start < added.at || end < start || end > removed.at)
                || checks
                    .iter()
                    .filter(|c| c.check.same_check_as(check))
                    .count()
                    != 1
            {
                return Err("ambiguous, unsupported or out-of-window failing group check");
            }
            let mut like = baseline.iter().filter(|c| c.check.same_check_as(check));
            let main = like
                .next()
                .ok_or("no comparable check on the pinned base")?;
            if like.next().is_some()
                || !is_check_completed(&main.check)
                || !matches!(
                    main.check.conclusion.as_deref(),
                    Some("success" | "failure")
                )
                || main.check.completed_at.is_none_or(|at| at > removed.at)
                || failed.app_id != main.app_id
                || failed.app_id.is_none_or(|id| id == 0)
            {
                return Err("ambiguous, late or incomparable base check");
            }
            let run_id = check.run_id.ok_or("missing group Actions run")?;
            let base_run_id = main.check.run_id.ok_or("missing base Actions run")?;
            for (id, sha) in [(run_id, group), (base_run_id, base)] {
                if let std::collections::btree_map::Entry::Vacant(slot) = runs.entry(id) {
                    let run = github
                        .delivery_run(repo, sha, id)
                        .await
                        .map_err(|_| "Actions run or attempt jobs unavailable for this SHA")?;
                    trace.links.push(self.redact(&run.url));
                    slot.insert(run);
                }
            }
            let run = &runs[&run_id];
            let reference = &runs[&base_run_id];
            let branch = &self.ctx.default_branch;
            if run.event != "merge_group"
                || !(run.conclusion == "failure"
                    || (run.conclusion == "startup_failure"
                        && check.conclusion.as_deref() == Some("startup_failure")))
                || run
                    .branch
                    .rsplit_once('/')
                    .is_none_or(|(prefix, _)| prefix != format!("gh-readonly-queue/{branch}"))
                || reference.event != "push"
                || reference.branch != *branch
                || run.workflow_id != reference.workflow_id
            {
                return Err("run trigger, target, workflow or result differs from check evidence");
            }
            let job_id = verified_job(run, failed)?.id;
            let base_job = verified_job(reference, main)?;
            let log = github
                .delivery_job_log(repo, job_id)
                .await
                .map_err(|_| "failed job log unavailable")?;
            let log = self.redact(&log);
            let class = classify_ci_failure(check, std::slice::from_ref(&main.check), Some(&log))
                .classification;
            if class == CiFailureClass::Unknown
                || classification
                    .replace(class)
                    .is_some_and(|prior| prior != class)
            {
                return Err("mixed or inconclusive group failures");
            }
            let name = self.redact(&check.name);
            logs.push(FailedJobLog {
                job_name: name.clone(),
                log,
            });
            failures.push(QueueFailure {
                check_id: check.id,
                run_id,
                attempt: run.attempt,
                job_id,
                workflow_id: run.workflow_id,
                base_check_id: main.check.id,
                base_run_id,
                base_attempt: reference.attempt,
                base_job_id: base_job.id,
                base_conclusion: base_job.conclusion.clone(),
                name,
            });
        }
        let class = classification.ok_or("no failed group checks")?;
        for (id, run) in runs {
            if run.event == "merge_group"
                && run.jobs.iter().any(|job| {
                    !is_check_passing_conclusion(Some(&job.conclusion))
                        && !failures
                            .iter()
                            .any(|f| f.run_id == id && f.job_id == job.id)
                })
            {
                return Err("unmatched failed job on the group attempt");
            }
            if github.get_workflow_run_attempt(repo, id).await.ok() != Some(run.attempt) {
                return Err("Actions attempt changed or could not be reverified");
            }
        }
        trace.failures = failures;
        trace.logs = format_ci_logs_with_budget(&logs, self.config.prompts.budgets.ci_logs_bytes).0;
        Ok(QueueCause::Ci(class))
    }
}

fn verified_job<'a>(run: &'a DeliveryRun, check: &DeliveryCheck) -> Evidence<&'a DeliveryJob> {
    if check.suite_id != Some(run.suite_id)
        || check.check.app_slug.as_deref() != Some("github-actions")
    {
        return Err("Actions producer or check suite mismatch");
    }
    run.jobs
        .iter()
        .find(|job| {
            job.check_id == check.check.id
                && job.name == check.check.name
                && Some(&job.conclusion) == check.check.conclusion.as_ref()
        })
        .ok_or("check has no matching job in the current attempt")
}

fn submission<'a>(
    live: &'a DeliveryPr,
    record: &DeliveryRecord,
    timeout: u64,
) -> Evidence<(&'a DeliveryEvent, &'a DeliveryEvent)> {
    let mut events = live.events.iter().filter(|e| e.at >= record.intent_at);
    let (Some(add), Some(remove), None) = (events.next(), events.next(), events.next()) else {
        return Err("no unique admission and removal after intent");
    };
    let (
        DeliveryEventKind::Added {
            queue_id: Some(queue),
        },
        DeliveryEventKind::Removed {
            queue_id: Some(other),
            ..
        },
    ) = (&add.kind, &remove.kind)
    else {
        return Err("missing queue admission or removal identity");
    };
    if queue != other
        || add
            .actor
            .as_ref()
            .is_none_or(|a| !live.pr.is_authored_by(&a.login))
        || (add.at - record.intent_at)
            .to_std()
            .is_ok_and(|age| age.as_secs() > timeout)
    {
        return Err("queue, actor or submission window mismatch");
    }
    Ok((add, remove))
}
