//! ADR 0032: merge cohort divided by activity in the same half-open interval.
use super::KpisQueryService;
use chrono::{DateTime, Datelike, Duration, Months, Utc};
use fabrica_core::active_throughput::{ActiveEvidence, ActiveScope, Merger};
use fabrica_core::telemetry::{DEFAULT_WORKFLOW, WorkflowId};
use fabrica_core::telemetry_api::{
    MAX_THROUGHPUT_BUCKETS, MAX_TOPOLOGY_UNITS, TelemetryStore, TelemetryStoreError as Error,
    ThroughputBucketUnit, checked_floor_utc_bucket,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use utoipa::{IntoParams, ToSchema};

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ActiveBucketUnit {
    Hour,
    #[default]
    Day,
    Week,
    Month,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ActiveSamples {
    Merges,
    Activity,
    Exclusions,
}

#[derive(Clone, Default, Debug, Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct ActiveThroughputQuery {
    /// One owner/name or omit for all repositories.
    pub repo: Option<String>,
    /// Contribution view: authored merges and this agent's execution, including reviews.
    pub agent: Option<String>,
    /// Only `feature_delivery` is supported. Model filtering is not supported.
    pub workflow: Option<WorkflowId>,
    /// Inclusive UTC start (use instead of window).
    pub from: Option<DateTime<Utc>>,
    /// Exclusive UTC end; defaults to now. Pin for subsequent pages.
    pub to: Option<DateTime<Utc>>,
    /// 24h, 7d (default), 30d or 90d.
    pub window: Option<String>,
    /// UTC calendar unit (default day).
    pub bucket: Option<ActiveBucketUnit>,
    /// Trailing 7d or 30d at each bucket end, only with a full lookback.
    pub rolling: Option<String>,
    /// Request a contributor page in addition to the series.
    pub samples: Option<ActiveSamples>,
    /// Narrow contributors to a returned bucket or rolling interval.
    pub sample_from: Option<DateTime<Utc>>,
    pub sample_to: Option<DateTime<Utc>>,
    /// Pin to the evidence revision from the original read.
    pub revision: Option<String>,
    /// Opaque continuation for the same bounds, filters and sample kind.
    pub cursor: Option<String>,
    /// Contributor page size (default 25, maximum 100).
    pub limit: Option<usize>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ActiveThroughputSample {
    pub from: DateTime<Utc>,
    pub to: DateTime<Utc>,
    pub autonomous_merged_prs: u32,
    pub human_merged_prs: u32,
    pub unknown_merger: u32,
    pub unknown_author: u32,
    /// GitHub-only completions without linked runner history.
    pub untracked_merges: u32,
    pub autonomous_share: Option<f64>,
    pub active_agents: usize,
    pub active_agent_hours: f64,
    /// Author and reviewer hours may overlap. Do not add them.
    pub author_hours: f64,
    pub reviewer_hours: f64,
    pub missing_intervals: usize,
    pub prs_per_active_agent_hour: Option<f64>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ActiveThroughputBucket {
    pub is_partial: bool,
    pub sample: ActiveThroughputSample,
    /// Absent when not requested or the trailing interval extends outside the read.
    pub rolling: Option<ActiveThroughputSample>,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ActiveContributor {
    Merge {
        repo: String,
        issue_number: Option<u64>,
        pr_number: u64,
        owner: Option<String>,
        merged_at: Option<DateTime<Utc>>,
        sha: Option<String>,
        actor: Option<String>,
        merger: Merger,
        untracked: bool,
    },
    /// Clipped evidence before per-agent union. A null start denotes a missing interval.
    Execution {
        repo: String,
        issue_number: Option<u64>,
        pr_number: Option<u64>,
        agent: String,
        reviewer: bool,
        start_ms: Option<i64>,
        end_ms: i64,
    },
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ActiveThroughputSeries {
    pub repo: Option<String>,
    pub agent: Option<String>,
    pub from: DateTime<Utc>,
    pub to: DateTime<Utc>,
    pub observed_at: DateTime<Utc>,
    pub bucket: ActiveBucketUnit,
    pub rolling: Option<String>,
    pub evaluated: usize,
    /// Narrow the query on overflow. No partial totals or sample pages are returned.
    pub truncated: bool,
    pub revision: Option<String>,
    /// Undated candidates across this scope, never assigned to a time window.
    pub unverified_merge_time: Option<usize>,
    pub summary: Option<ActiveThroughputSample>,
    pub buckets: Vec<ActiveThroughputBucket>,
    pub contributors: Vec<ActiveContributor>,
    pub next_cursor: Option<String>,
}

pub(super) fn invalid(message: &str) -> Error {
    Error::Validation(message.into())
}

fn bounds_error() -> Error {
    invalid("use a nonempty UTC [from,to) interval of at most 90 days")
}

pub(super) fn merge_scope(
    repo: Option<&str>,
    agent: Option<&str>,
    from: Option<DateTime<Utc>>,
    to: Option<DateTime<Utc>>,
    window: Option<&str>,
    now: DateTime<Utc>,
) -> Result<ActiveScope, Error> {
    let to = to.unwrap_or(now);
    let from = match (from, window) {
        (Some(from), None) => from,
        (Some(_), Some(_)) => return Err(invalid("choose from or window, not both")),
        (None, window) => to
            .checked_sub_signed(Duration::days(match window {
                Some("24h") => 1,
                Some("7d") | None => 7,
                Some("30d") => 30,
                Some("90d") => 90,
                _ => return Err(invalid("window must be 24h, 7d, 30d or 90d")),
            }))
            .ok_or_else(bounds_error)?,
    };
    if from >= to || to - from > Duration::days(90) || from.year() < 1 || to.year() > 9999 {
        return Err(bounds_error());
    }
    if repo.into_iter().chain(agent).any(|s| s.trim().is_empty()) {
        return Err(invalid("repo and agent filters cannot be blank"));
    }
    Ok(ActiveScope {
        from,
        to,
        repo: repo.map(|r| r.trim().to_owned()),
        agent: agent.map(|a| a.trim().to_ascii_lowercase()),
    })
}

pub(super) fn contributor_range(
    scope: &ActiveScope,
    from: Option<DateTime<Utc>>,
    to: Option<DateTime<Utc>>,
    limit: Option<usize>,
) -> Result<(DateTime<Utc>, DateTime<Utc>), Error> {
    if !matches!(limit, None | Some(1..=100)) {
        return Err(invalid("limit must be between 1 and 100"));
    }
    let lo = from.unwrap_or(scope.from);
    let hi = to.unwrap_or(scope.to);
    if lo < scope.from || hi > scope.to || lo >= hi {
        return Err(invalid(
            "contributor interval must be within the query window",
        ));
    }
    Ok((lo, hi))
}

pub(super) fn trailing_duration(rolling: Option<&str>) -> Result<Option<Duration>, Error> {
    match rolling {
        None => Ok(None),
        Some("7d") => Ok(Some(Duration::days(7))),
        Some("30d") => Ok(Some(Duration::days(30))),
        _ => Err(invalid("rolling must be 7d or 30d")),
    }
}

impl ActiveThroughputQuery {
    fn scope(&self, now: DateTime<Utc>) -> Result<ActiveScope, Error> {
        if self
            .workflow
            .as_ref()
            .is_some_and(|w| w.as_str() != DEFAULT_WORKFLOW)
        {
            return Err(invalid("active throughput only supports feature_delivery"));
        }
        let scope = merge_scope(
            self.repo.as_deref(),
            self.agent.as_deref(),
            self.from,
            self.to,
            self.window.as_deref(),
            now,
        )?;
        if self.samples.is_none()
            && (self.cursor.is_some()
                || self.limit.is_some()
                || self.sample_from.is_some()
                || self.sample_to.is_some())
        {
            return Err(invalid("specify samples for contributor queries"));
        }
        contributor_range(&scope, self.sample_from, self.sample_to, self.limit)?;
        Ok(scope)
    }
}

pub(super) struct BucketBounds {
    pub from: DateTime<Utc>,
    pub to: DateTime<Utc>,
    pub is_partial: bool,
}

pub(super) fn calendar(
    scope: &ActiveScope,
    unit: ActiveBucketUnit,
) -> Result<Vec<BucketBounds>, Error> {
    let mut start = match unit {
        ActiveBucketUnit::Hour => checked_floor_utc_bucket(scope.from, ThroughputBucketUnit::Hour),
        ActiveBucketUnit::Day => checked_floor_utc_bucket(scope.from, ThroughputBucketUnit::Day),
        ActiveBucketUnit::Week => checked_floor_utc_bucket(scope.from, ThroughputBucketUnit::Week),
        ActiveBucketUnit::Month => scope
            .from
            .with_day(1)
            .and_then(|d| checked_floor_utc_bucket(d, ThroughputBucketUnit::Day)),
    }
    .ok_or_else(bounds_error)?;
    let mut bounds = vec![];
    while start < scope.to {
        if bounds.len() == MAX_THROUGHPUT_BUCKETS {
            return Err(invalid(
                "more than 366 buckets; narrow the window or choose a coarser bucket",
            ));
        }
        let end = match unit {
            ActiveBucketUnit::Hour => start.checked_add_signed(Duration::hours(1)),
            ActiveBucketUnit::Day => start.checked_add_signed(Duration::days(1)),
            ActiveBucketUnit::Week => start.checked_add_signed(Duration::weeks(1)),
            ActiveBucketUnit::Month => start.checked_add_months(Months::new(1)),
        }
        .ok_or_else(bounds_error)?;
        bounds.push(BucketBounds {
            from: scope.from.max(start),
            to: scope.to.min(end),
            is_partial: start < scope.from || end > scope.to,
        });
        start = end;
    }
    Ok(bounds)
}

#[allow(clippy::cast_precision_loss)]
fn sample(
    evidence: &ActiveEvidence,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> ActiveThroughputSample {
    let mut auto = 0_u32;
    let mut human = 0_u32;
    let mut unknown = 0_u32;
    let mut unknown_author = 0;
    let mut untracked_merges = 0;
    for m in &evidence.merges {
        if m.merged_at.is_some_and(|at| (from..to).contains(&at)) {
            unknown_author += u32::from(m.owner.is_none());
            untracked_merges += u32::from(m.untracked);
            match m.merger() {
                Merger::Autonomous => auto += 1,
                Merger::Human => human += 1,
                Merger::Unknown => unknown += 1,
            }
        }
    }
    let effort = evidence.effort(from.timestamp_millis(), to.timestamp_millis());
    let hours = |ms: u64| ms as f64 / 3_600_000.0;
    let active = hours(effort.active_ms);
    ActiveThroughputSample {
        from,
        to,
        autonomous_merged_prs: auto,
        human_merged_prs: human,
        unknown_merger: unknown,
        unknown_author,
        untracked_merges,
        autonomous_share: (auto + human > 0).then(|| f64::from(auto) / f64::from(auto + human)),
        active_agents: effort.agents,
        active_agent_hours: active,
        author_hours: hours(effort.author_ms),
        reviewer_hours: hours(effort.reviewer_ms),
        missing_intervals: effort.missing,
        prs_per_active_agent_hour: (active > 0.0 && effort.missing == 0 && untracked_merges == 0)
            .then(|| f64::from(auto) / active),
    }
}

pub(super) fn digest(value: &impl Serialize) -> Result<String, Error> {
    let bytes =
        serde_json::to_vec(value).map_err(|e| Error::Query(format!("evidence revision: {e}")))?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
}

pub(super) fn cursor_offset(cursor: Option<&str>, prefix: &str) -> Result<usize, Error> {
    Ok(match cursor {
        None => 0,
        Some(c) => c
            .split_once(':')
            .filter(|(hash, _)| *hash == prefix)
            .and_then(|(_, n)| n.parse::<usize>().ok())
            .filter(|n| *n <= MAX_TOPOLOGY_UNITS)
            .ok_or_else(|| {
                invalid("stale or mismatched contributor cursor; refresh with pinned bounds")
            })?,
    })
}

impl ActiveThroughputSeries {
    fn page(
        &mut self,
        query: &ActiveThroughputQuery,
        evidence: &ActiveEvidence,
        kind: ActiveSamples,
    ) -> Result<(), Error> {
        let from = query.sample_from.unwrap_or(self.from);
        let to = query.sample_to.unwrap_or(self.to);
        let prefix = digest(&(&self.revision, kind, from, to))?;
        let offset = cursor_offset(query.cursor.as_deref(), &prefix)?;
        let merges = evidence
            .merges
            .iter()
            .filter(|m| match kind {
                ActiveSamples::Activity => false,
                ActiveSamples::Merges => m.merged_at.is_some_and(|at| (from..to).contains(&at)),
                ActiveSamples::Exclusions => m.merged_at.is_none_or(|at| {
                    (from..to).contains(&at)
                        && (m.merger() == Merger::Unknown || m.untracked || m.owner.is_none())
                }),
            })
            .map(|m| ActiveContributor::Merge {
                repo: m.repo.clone(),
                pr_number: m.pr_number,
                issue_number: m.issue_number,
                owner: m.owner.clone(),
                actor: m.actor.clone(),
                sha: m.sha.clone(),
                merged_at: m.merged_at,
                merger: m.merger(),
                untracked: m.untracked,
            });
        let activity = evidence
            .activity
            .iter()
            .filter(|x| match kind {
                ActiveSamples::Merges => false,
                ActiveSamples::Activity => x.start_ms.is_some(),
                ActiveSamples::Exclusions => x.start_ms.is_none(),
            })
            .filter_map(|x| x.clipped(from.timestamp_millis(), to.timestamp_millis()))
            .map(|x| ActiveContributor::Execution {
                repo: x.repo,
                pr_number: x.pr_number,
                issue_number: x.issue_number,
                agent: x.agent,
                reviewer: x.reviewer,
                start_ms: x.start_ms,
                end_ms: x.end_ms,
            });
        let limit = query.limit.unwrap_or(25);
        let mut items = merges.chain(activity).skip(offset);
        self.contributors = items.by_ref().take(limit).collect();
        if items.next().is_some() {
            self.next_cursor = Some(format!("{prefix}:{}", offset + limit));
        }
        Ok(())
    }
}

impl<S: TelemetryStore + ?Sized> KpisQueryService<S> {
    pub async fn active_throughput(
        &self,
        query: &ActiveThroughputQuery,
        now: DateTime<Utc>,
    ) -> Result<ActiveThroughputSeries, Error> {
        let scope = query.scope(now)?;
        let unit = query.bucket.unwrap_or_default();
        let bounds = calendar(&scope, unit)?;
        let trailing = trailing_duration(query.rolling.as_deref())?;
        let mut evidence = self.store.active_evidence(&scope).await?;
        let count = evidence.activity.len() + evidence.merges.len();
        let mut response = ActiveThroughputSeries {
            repo: scope.repo.clone(),
            agent: scope.agent.clone(),
            from: scope.from,
            to: scope.to,
            observed_at: now,
            bucket: unit,
            rolling: query.rolling.clone(),
            evaluated: count.min(MAX_TOPOLOGY_UNITS),
            truncated: count > MAX_TOPOLOGY_UNITS,
            revision: None,
            unverified_merge_time: None,
            summary: None,
            buckets: vec![],
            contributors: vec![],
            next_cursor: None,
        };
        if response.truncated {
            if query.cursor.is_some() || query.revision.is_some() {
                return Err(invalid("evidence changed; narrow the window and refresh"));
            }
            return Ok(response);
        }
        evidence.merges.sort_unstable();
        evidence.activity.sort_unstable();
        evidence.activity.dedup();
        let revision = digest(&(&scope, &evidence))?;
        if query.revision.as_ref().is_some_and(|r| r != &revision) {
            return Err(invalid("evidence changed; refresh the series"));
        }
        response.revision = Some(revision);
        response.unverified_merge_time = Some(
            evidence
                .merges
                .iter()
                .filter(|m| m.merged_at.is_none())
                .count(),
        );
        response.summary = Some(sample(&evidence, scope.from, scope.to));
        for BucketBounds {
            from,
            to,
            is_partial,
        } in bounds
        {
            response.buckets.push(ActiveThroughputBucket {
                is_partial,
                sample: sample(&evidence, from, to),
                rolling: trailing
                    .map(|d| to - d)
                    .filter(|start| *start >= scope.from)
                    .map(|start| sample(&evidence, start, to)),
            });
        }
        if let Some(kind) = query.samples {
            response.page(query, &evidence, kind)?;
        }
        Ok(response)
    }
}
