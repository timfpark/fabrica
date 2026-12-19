//! Strict, uncached CI reads for ADR 0023. No PR-head or latest-attempt fallback.

use super::{GhCheckRun, GhClient, GhCommitStatus, GhError, GhExecutor, GitHubId};
use fabrica_core::attempt::is_valid_sha40;
use fabrica_core::delivery::{DeliveryCheck, DeliveryJob, DeliveryRun};
use serde::Deserialize;
use std::collections::HashSet;

#[derive(Deserialize)]
struct Check {
    head_sha: String,
    app: Option<App>,
    check_suite: Option<GitHubId>,
    #[serde(flatten)]
    raw: GhCheckRun,
}

#[derive(Deserialize)]
struct App {
    id: u64,
    slug: Option<String>,
}

#[derive(Deserialize)]
struct Run {
    id: u64,
    repository: Repository,
    head_sha: String,
    head_branch: String,
    event: String,
    workflow_id: u64,
    check_suite_id: u64,
    run_attempt: u32,
    status: String,
    conclusion: String,
    html_url: String,
}

#[derive(Deserialize)]
struct Repository {
    full_name: String,
}

#[derive(Deserialize)]
struct Job {
    id: u64,
    run_id: u64,
    run_attempt: u32,
    head_sha: String,
    check_run_url: String,
    name: String,
    status: String,
    conclusion: String,
}

fn invalid() -> GhError {
    GhError::Json("incomplete or inconsistent delivery CI evidence".into())
}

impl<E: GhExecutor> GhClient<E> {
    async fn delivery_pages<P: serde::de::DeserializeOwned, T>(
        &self,
        path: &str,
        mut extract: impl FnMut(P) -> (usize, Vec<T>),
    ) -> Result<Vec<T>, GhError> {
        let mut total = None;
        let mut changed = false;
        let (items, _) = self
            .get_paginated(path, false, |page| {
                let (count, items) = extract(page);
                changed |= total.replace(count).is_some_and(|prior| prior != count);
                items
            })
            .await?;
        if changed || total != Some(items.len()) {
            return Err(GhError::Pagination(
                "partial or changing delivery CI results".into(),
            ));
        }
        Ok(items)
    }

    pub(crate) async fn delivery_checks(
        &self,
        repo: &str,
        sha: &str,
        include_statuses: bool,
    ) -> Result<Vec<DeliveryCheck>, GhError> {
        #[derive(Deserialize)]
        struct Checks {
            total_count: usize,
            check_runs: Vec<Check>,
        }
        #[derive(Deserialize)]
        struct Statuses {
            sha: String,
            total_count: usize,
            statuses: Vec<GhCommitStatus>,
        }
        if !is_valid_sha40(sha) {
            return Err(invalid());
        }
        let path = format!("/repos/{repo}/commits/{sha}");
        let runs = self
            .delivery_pages(&format!("{path}/check-runs?per_page=100"), |p: Checks| {
                (p.total_count, p.check_runs)
            })
            .await?;
        let mut checks = Vec::new();
        let mut ids = HashSet::new();
        for run in runs {
            if run.head_sha != sha
                || run.raw.id == 0
                || !ids.insert(run.raw.id)
                || run.raw.name.trim().is_empty()
            {
                return Err(invalid());
            }
            let mut check = run.raw.into_check_run_info();
            check.app_slug = run.app.as_ref().and_then(|a| a.slug.clone());
            check.details_url = check.details_url.map(|url| self.redact(&url));
            checks.push(DeliveryCheck {
                check,
                app_id: run.app.map(|a| a.id),
                suite_id: run.check_suite.map(|s| s.id),
            });
        }
        if include_statuses {
            let mut same_sha = true;
            let statuses = self
                .delivery_pages(&format!("{path}/status?per_page=100"), |p: Statuses| {
                    same_sha &= p.sha == sha;
                    (p.total_count, p.statuses)
                })
                .await?;
            if !same_sha {
                return Err(invalid());
            }
            ids.clear();
            for status in statuses {
                if status.id == 0 || !ids.insert(status.id) || status.context.trim().is_empty() {
                    return Err(invalid());
                }
                let mut check = status.into_check_run_info();
                check.details_url = check.details_url.map(|url| self.redact(&url));
                check.description = check.description.map(|s| self.redact(&s));
                checks.push(DeliveryCheck {
                    check,
                    app_id: None,
                    suite_id: None,
                });
            }
        }
        Ok(checks)
    }

    pub(crate) async fn delivery_run(
        &self,
        repo: &str,
        sha: &str,
        run_id: u64,
    ) -> Result<DeliveryRun, GhError> {
        #[derive(Deserialize)]
        struct Jobs {
            total_count: usize,
            jobs: Vec<Job>,
        }
        let path = format!("/repos/{repo}/actions/runs/{run_id}");
        let run: Run = self.delivery_get(&path).await?;
        if !is_valid_sha40(sha)
            || run_id == 0
            || run.id != run_id
            || run.head_sha != sha
            || !run.repository.full_name.eq_ignore_ascii_case(repo)
            || run.run_attempt == 0
            || run.workflow_id == 0
            || run.check_suite_id == 0
            || run.status != "completed"
        {
            return Err(invalid());
        }
        let path = format!("{path}/attempts/{}/jobs?per_page=100", run.run_attempt);
        let rows = self
            .delivery_pages(&path, |p: Jobs| (p.total_count, p.jobs))
            .await?;
        let prefix = format!(
            "{}/repos/{}/check-runs/",
            self.api_base_url.trim_end_matches('/'),
            run.repository.full_name
        );
        let mut ids = HashSet::new();
        let mut checks = HashSet::new();
        let mut jobs = Vec::new();
        for job in rows {
            let check_id = job
                .check_run_url
                .strip_prefix(&prefix)
                .and_then(|s| s.parse::<u64>().ok())
                .ok_or_else(invalid)?;
            if job.run_id != run_id
                || job.head_sha != sha
                || job.run_attempt != run.run_attempt
                || job.status != "completed"
                || job.id == 0
                || check_id == 0
                || !ids.insert(job.id)
                || !checks.insert(check_id)
            {
                return Err(invalid());
            }
            jobs.push(DeliveryJob {
                id: job.id,
                check_id,
                name: job.name,
                conclusion: job.conclusion,
            });
        }
        Ok(DeliveryRun {
            workflow_id: run.workflow_id,
            suite_id: run.check_suite_id,
            attempt: run.run_attempt,
            event: run.event,
            branch: run.head_branch,
            url: self.redact(&run.html_url),
            conclusion: run.conclusion,
            jobs,
        })
    }

    pub(crate) async fn delivery_job_log(
        &self,
        repo: &str,
        job_id: u64,
    ) -> Result<String, GhError> {
        let args = [
            "api".into(),
            format!("/repos/{repo}/actions/jobs/{job_id}/logs"),
        ];
        let output = self.run_raw(&args, None).await?;
        if !output.success() || output.stdout.trim().is_empty() {
            return Err(GhError::CommandFailed {
                exit_code: output.status_code,
                message: "failed job log unavailable".into(),
            });
        }
        Ok(self.redact(&output.stdout))
    }
}
