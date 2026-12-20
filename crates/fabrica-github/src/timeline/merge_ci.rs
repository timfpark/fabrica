use super::{ApiActor, HttpGitHubTimelineClient, RawConditionalPage, validate_repo_slug};
use chrono::{DateTime, SubsecRound, Utc};
use fabrica_core::attempt::is_valid_sha40;
use fabrica_core::merge_ci::{
    CI_WINDOW, CiJob, CiOutcome, CiRun, MergeCi, MergeKey, VerifiedMerge,
};
use fabrica_core::telemetry_api::GitHubTimelineClientError as Error;
use serde::{Deserialize, de::DeserializeOwned};
use std::collections::HashSet;
use url::form_urlencoded;

const MAX_ATTEMPTS: u32 = 5;

#[derive(Deserialize)]
struct Repo {
    full_name: String,
    default_branch: Option<String>,
}

#[derive(Deserialize)]
struct Base {
    #[serde(rename = "ref")]
    branch: String,
    repo: Repo,
}

#[derive(Deserialize)]
struct Pull {
    number: u64,
    merged: bool,
    merged_at: Option<DateTime<Utc>>,
    merged_by: Option<ApiActor>,
    merge_commit_sha: Option<String>,
    base: Base,
}

#[derive(Deserialize)]
struct AssociatedPull {
    number: u64,
}

#[derive(Deserialize)]
struct Commit {
    sha: String,
    parents: Vec<Parent>,
}

#[derive(Deserialize)]
struct Parent {
    sha: String,
}

#[derive(Deserialize)]
struct Runs {
    total_count: usize,
    workflow_runs: Vec<Run>,
}

#[derive(Deserialize)]
struct Run {
    id: u64,
    workflow_id: u64,
    run_attempt: u32,
    repository: Repo,
    event: String,
    path: String,
    head_branch: Option<String>,
    head_sha: String,
    created_at: DateTime<Utc>,
    status: String,
    conclusion: Option<String>,
}

#[derive(Deserialize)]
struct Jobs {
    total_count: usize,
    jobs: Vec<Job>,
}

#[derive(Deserialize)]
struct Job {
    id: u64,
    run_id: u64,
    run_attempt: u32,
    head_sha: String,
    name: String,
    completed_at: Option<DateTime<Utc>>,
    status: String,
    conclusion: Option<String>,
}

fn outcome(status: &str, conclusion: Option<&str>) -> CiOutcome {
    match (status, conclusion) {
        ("completed", Some("success")) => CiOutcome::Passed,
        ("completed", Some("failure" | "timed_out")) => CiOutcome::Failed,
        ("completed", Some("cancelled")) => CiOutcome::Cancelled,
        ("queued" | "in_progress" | "waiting" | "pending" | "requested", None) => {
            CiOutcome::Pending
        }
        _ => CiOutcome::Incomplete,
    }
}

pub(super) struct Read<'a> {
    client: &'a HttpGitHubTimelineClient,
    repo: &'a str,
    base: String,
    through: Option<DateTime<Utc>>,
}

impl<'a> Read<'a> {
    pub(super) fn new(
        client: &'a HttpGitHubTimelineClient,
        key: &'a MergeKey,
    ) -> Result<Self, Error> {
        let (owner, name) = validate_repo_slug(&key.repo)?;
        Ok(Self {
            client,
            repo: &key.repo,
            base: format!(
                "{}/repos/{owner}/{name}",
                client.api_base_url.trim_end_matches('/')
            ),
            through: Some(Utc::now().trunc_subsecs(0)),
        })
    }

    // Never infer a complete check set from a truncated page or a missing attempt.
    pub(super) async fn get<T: DeserializeOwned>(&mut self, path: &str) -> Result<T, Error> {
        let url = format!("{}/{path}", self.base);
        let RawConditionalPage::Modified { page, .. } = self
            .client
            .get_conditional_raw(self.repo, &url, None)
            .await?
        else {
            return Err(Error::Request(
                "unexpected 304 on merge evidence read".into(),
            ));
        };
        if page.link.is_some() {
            return Err(Error::Request(
                "merge evidence exceeds single-page limit".into(),
            ));
        }
        self.through = self.through.zip(page.server_date).map(|(a, b)| a.min(b));
        serde_json::from_str(&page.body)
            .map_err(|e| Error::Request(format!("invalid merge evidence response: {e}")))
    }

    async fn verify(&mut self, key: &MergeKey) -> Result<Option<VerifiedMerge>, Error> {
        let pr: Pull = self.get(&format!("pulls/{}", key.pr_number)).await?;
        let (Some(sha), Some(merged_at), Some(actor)) =
            (pr.merge_commit_sha, pr.merged_at, pr.merged_by)
        else {
            return Ok(None);
        };
        if !pr.merged
            || pr.number != key.pr_number
            || !is_valid_sha40(&sha)
            || actor.login.trim().is_empty()
            || pr.base.branch.is_empty()
            || !pr.base.repo.full_name.eq_ignore_ascii_case(self.repo)
            || pr.base.repo.default_branch.as_ref() != Some(&pr.base.branch)
        {
            return Ok(None);
        }
        let pulls: Vec<AssociatedPull> = self
            .get(&format!("commits/{sha}/pulls?per_page=100"))
            .await?;
        if pulls.len() != 1 || pulls[0].number != key.pr_number {
            return Ok(None);
        }
        let commit: Commit = self.get(&format!("git/commits/{sha}")).await?;
        let Some(parent) = commit.parents.first() else {
            return Ok(None);
        };
        if commit.sha != sha || !is_valid_sha40(&parent.sha) || parent.sha == sha {
            return Ok(None);
        }
        Ok(Some(VerifiedMerge {
            key: key.clone(),
            default_branch: pr.base.branch,
            sha,
            first_parent: parent.sha.clone(),
            merged_at,
            merged_by: actor.login,
        }))
    }

    async fn run(&mut self, merge: &VerifiedMerge) -> Result<Option<CiRun>, Error> {
        let query = form_urlencoded::Serializer::new(String::new())
            .append_pair("event", "push")
            .append_pair("branch", &merge.default_branch)
            .append_pair("head_sha", &merge.sha)
            .append_pair("per_page", "100")
            .finish();
        let runs: Runs = self.get(&format!("actions/runs?{query}")).await?;
        if runs.total_count != runs.workflow_runs.len() || runs.total_count > 100 {
            return Err(Error::Request("incomplete Actions run list".into()));
        }
        let mut applicable = runs.workflow_runs.into_iter().filter(|r| {
            r.repository.full_name.eq_ignore_ascii_case(self.repo)
                && r.event == "push"
                && r.head_branch.as_ref() == Some(&merge.default_branch)
                && r.head_sha == merge.sha
                && matches!(
                    r.path.as_str(),
                    ".github/workflows/ci.yml" | ".github/workflows/ci.yaml"
                )
                && (merge.merged_at..merge.merged_at + CI_WINDOW).contains(&r.created_at)
        });
        let Some(run) = applicable.next() else {
            return Ok(None);
        };
        if applicable.next().is_some()
            || run.id == 0
            || run.workflow_id == 0
            || !(1..=MAX_ATTEMPTS).contains(&run.run_attempt)
        {
            return Err(Error::Request(
                "ambiguous or unsupported Actions run/attempt".into(),
            ));
        }
        Ok(Some(CiRun {
            workflow_id: run.workflow_id,
            run_id: run.id,
            attempt: run.run_attempt,
            created_at: run.created_at,
            outcome: outcome(&run.status, run.conclusion.as_deref()),
        }))
    }

    async fn jobs(&mut self, merge: &VerifiedMerge, run: &CiRun) -> Result<Vec<CiJob>, Error> {
        let mut jobs = Vec::new();
        let mut ids = HashSet::new();
        for attempt in 1..=run.attempt {
            let page: Jobs = self
                .get(&format!(
                    "actions/runs/{}/attempts/{attempt}/jobs?per_page=100",
                    run.run_id
                ))
                .await?;
            if page.total_count != page.jobs.len()
                || page.total_count > 100
                || (page.jobs.is_empty()
                    && (attempt < run.attempt || run.outcome == CiOutcome::Passed))
            {
                return Err(Error::Request("incomplete Actions job list".into()));
            }
            let mut names = HashSet::new();
            for j in page.jobs {
                if j.run_id != run.run_id
                    || j.run_attempt != attempt
                    || j.head_sha != merge.sha
                    || j.id == 0
                    || !ids.insert(j.id)
                    || j.name.trim().is_empty()
                    || !names.insert(j.name.clone())
                    || j.completed_at.is_some_and(|at| at < run.created_at)
                    || (j.status == "completed") != j.completed_at.is_some()
                {
                    return Err(Error::Request(
                        "ambiguous Actions job identity or completion".into(),
                    ));
                }
                jobs.push(CiJob {
                    id: j.id,
                    name: j.name,
                    attempt,
                    completed_at: j.completed_at,
                    outcome: outcome(&j.status, j.conclusion.as_deref()),
                });
            }
        }
        Ok(jobs)
    }
}

impl HttpGitHubTimelineClient {
    pub(super) async fn read_merge(&self, key: &MergeKey) -> Result<Option<VerifiedMerge>, Error> {
        Read::new(self, key)?.verify(key).await
    }

    pub(super) async fn read_merge_ci(&self, merge: &VerifiedMerge) -> Result<MergeCi, Error> {
        let mut read = Read::new(self, &merge.key)?;
        let run = read.run(merge).await?;
        let jobs = match &run {
            Some(r) => read.jobs(merge, r).await?,
            None => vec![],
        };
        Ok(MergeCi {
            delivery: Some(merge.clone()),
            run,
            jobs,
            source_through: read.through,
            read_failure: None,
        })
    }
}
