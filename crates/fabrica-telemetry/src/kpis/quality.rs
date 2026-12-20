//! Post-merge rates use the same bounded merge clock as active throughput.
use super::KpisQueryService;
use super::active::{
    ActiveBucketUnit, calendar, contributor_range, cursor_offset, digest, invalid, merge_scope,
    trailing_duration,
};
use chrono::{DateTime, Utc};
use fabrica_core::quality::{FailureOrigin, QualityContributor, QualityObservation, QualityState};
use fabrica_core::telemetry_api::{
    MAX_TOPOLOGY_UNITS, TelemetryStore, TelemetryStoreError as Error,
};
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};

#[derive(Clone, Copy, Debug, Deserialize, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum QualitySignal {
    CiFailure,
    ConfirmedRegression,
    SevenDayRevert,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum QualitySamples {
    Affected,
    Measured,
    Exclusions,
}

#[derive(Default, Debug, Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct QualityQuery {
    /// One owner/name, or omit for all repositories.
    pub repo: Option<String>,
    /// Original author, not the merger or observer.
    pub agent: Option<String>,
    /// First linked implementation invocation's model.
    pub model: Option<String>,
    /// Inclusive original merge time, instead of window.
    pub from: Option<DateTime<Utc>>,
    /// Exclusive original merge time. Pin for subsequent pages.
    pub to: Option<DateTime<Utc>>,
    /// 24h, 7d (default), 30d or 90d.
    pub window: Option<String>,
    /// UTC calendar unit, default day.
    pub bucket: Option<ActiveBucketUnit>,
    /// 7d or 30d, unavailable until the entire interval fits.
    pub rolling: Option<String>,
    /// Restrict the contributor page, not the series, to this signal and population.
    pub signal: Option<QualitySignal>,
    pub samples: Option<QualitySamples>,
    /// Narrow the contributor page to a bucket or rolling interval.
    pub sample_from: Option<DateTime<Utc>>,
    pub sample_to: Option<DateTime<Utc>>,
    /// Reject changed evidence or maturity since the original read.
    pub revision: Option<String>,
    pub cursor: Option<String>,
    /// Contributor page size (default 25, maximum 100).
    pub limit: Option<usize>,
}

#[derive(Debug, Default, Serialize, ToSchema)]
pub struct QualityRate {
    pub affected: u32,
    /// Mature candidates, including gaps.
    pub eligible: u32,
    /// Mature candidates with complete observation. The rate denominator.
    pub measured: u32,
    pub per_100: Option<f64>,
    /// Measured share of all dated candidates, including immature deliveries.
    pub coverage: Option<f64>,
    pub pending: u32,
    /// Subset of pending, never included in affected.
    pub pending_hits: u32,
    pub unknown: u32,
    pub stale: u32,
    pub incomplete: u32,
    pub earliest_source_through: Option<DateTime<Utc>>,
    pub partial: bool,
}

impl QualityRate {
    fn add(&mut self, observation: &QualityObservation) {
        if let Some(at) = observation.source_through {
            self.earliest_source_through =
                Some(self.earliest_source_through.map_or(at, |prev| prev.min(at)));
        }
        match observation.state {
            QualityState::Affected => self.affected += 1,
            QualityState::CoveredNegative => (),
            QualityState::Pending | QualityState::PendingHit => {
                self.pending += 1;
                self.pending_hits += u32::from(observation.state == QualityState::PendingHit);
            }
            QualityState::Unknown => self.unknown += 1,
            QualityState::Stale => self.stale += 1,
            QualityState::Incomplete => self.incomplete += 1,
        }
        self.measured += u32::from(observation.state.measured());
    }

    fn finish(&mut self, count: u32) {
        self.eligible = count - self.pending;
        self.coverage = (count > 0).then(|| f64::from(self.measured) / f64::from(count));
        self.per_100 = (self.measured > 0)
            .then(|| 100.0 * f64::from(self.affected) / f64::from(self.measured));
        self.partial = self.measured < count;
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct QualitySample {
    pub from: DateTime<Utc>,
    pub to: DateTime<Utc>,
    pub sample_size: u32,
    pub untracked: u32,
    pub unknown_author: u32,
    pub unknown_model: u32,
    pub ci_failure: QualityRate,
    /// Partition of measured red revisions by exact first-parent comparison.
    pub ci_new: u32,
    pub ci_inherited: u32,
    pub ci_origin_unknown: u32,
    /// PRs excluded from CI for a non-unique revision.
    pub ci_shared_sha: u32,
    /// Overlaps the origin partition.
    pub ci_recovered: u32,
    pub confirmed_regression: QualityRate,
    pub seven_day_revert: QualityRate,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct QualityBucket {
    pub is_partial: bool,
    pub sample: QualitySample,
    pub rolling: Option<QualitySample>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct QualitySeries {
    pub repo: Option<String>,
    pub agent: Option<String>,
    pub model: Option<String>,
    pub from: DateTime<Utc>,
    pub to: DateTime<Utc>,
    /// Single observation cutoff for the summary, buckets and contributor page.
    pub as_of: DateTime<Utc>,
    pub bucket: ActiveBucketUnit,
    pub rolling: Option<String>,
    pub evaluated: usize,
    /// Narrow the window on overflow. No partial aggregates are returned.
    pub truncated: bool,
    pub revision: Option<String>,
    pub unverified_merge_time: Option<usize>,
    pub summary: Option<QualitySample>,
    pub buckets: Vec<QualityBucket>,
    pub contributors: Vec<QualityContributor>,
    pub next_cursor: Option<String>,
}

fn sample(rows: &[QualityContributor], from: DateTime<Utc>, to: DateTime<Utc>) -> QualitySample {
    let mut s = QualitySample {
        from,
        to,
        sample_size: 0,
        untracked: 0,
        unknown_author: 0,
        unknown_model: 0,
        ci_failure: QualityRate::default(),
        ci_new: 0,
        ci_inherited: 0,
        ci_origin_unknown: 0,
        ci_shared_sha: 0,
        ci_recovered: 0,
        confirmed_regression: QualityRate::default(),
        seven_day_revert: QualityRate::default(),
    };
    let before = |bound| rows.partition_point(|r| r.merged_at < Some(bound));
    for row in &rows[before(from)..before(to)] {
        s.sample_size += 1;
        s.untracked += u32::from(row.untracked);
        s.unknown_author += u32::from(row.author.is_none());
        s.unknown_model += u32::from(row.model.is_none());
        s.ci_shared_sha += u32::from(row.shared_sha);
        s.ci_failure.add(&row.ci_failure);
        s.confirmed_regression.add(&row.confirmed_regression);
        s.seven_day_revert.add(&row.seven_day_revert);
        if row.ci_failure.state == QualityState::Affected {
            s.ci_recovered += u32::from(row.recovered);
            match row.origin {
                Some(FailureOrigin::New) => s.ci_new += 1,
                Some(FailureOrigin::Inherited) => s.ci_inherited += 1,
                _ => s.ci_origin_unknown += 1,
            }
        }
    }
    s.ci_failure.finish(s.sample_size);
    s.confirmed_regression.finish(s.sample_size);
    s.seven_day_revert.finish(s.sample_size);
    s
}

impl QualityQuery {
    fn includes(&self, row: &QualityContributor) -> bool {
        let state = match self.signal {
            Some(QualitySignal::CiFailure) => row.ci_failure.state,
            Some(QualitySignal::ConfirmedRegression) => row.confirmed_regression.state,
            Some(QualitySignal::SevenDayRevert) => row.seven_day_revert.state,
            None => return true,
        };
        match self.samples {
            Some(QualitySamples::Affected) => state == QualityState::Affected,
            Some(QualitySamples::Measured) => state.measured(),
            Some(QualitySamples::Exclusions) => !state.measured(),
            None => true,
        }
    }
}

impl<S: TelemetryStore + ?Sized> KpisQueryService<S> {
    pub async fn quality(
        &self,
        query: &QualityQuery,
        now: DateTime<Utc>,
    ) -> Result<QualitySeries, Error> {
        let scope = merge_scope(
            query.repo.as_deref(),
            query.agent.as_deref(),
            query.from,
            query.to,
            query.window.as_deref(),
            now,
        )?;
        let model = query.model.as_deref().map(str::trim);
        if model == Some("") {
            return Err(invalid("model cannot be blank"));
        }
        if query.samples.is_some() != query.signal.is_some() {
            return Err(invalid(
                "specify both signal and samples to filter contributors",
            ));
        }
        let (lo, hi) = contributor_range(&scope, query.sample_from, query.sample_to, query.limit)?;
        let bucket = query.bucket.unwrap_or_default();
        let bounds = calendar(&scope, bucket)?;
        let trailing = trailing_duration(query.rolling.as_deref())?;
        let mut rows = self.store.quality_evidence(&scope, model, now).await?;
        let mut series = QualitySeries {
            repo: scope.repo.clone(),
            agent: scope.agent.clone(),
            model: model.map(str::to_owned),
            from: scope.from,
            to: scope.to,
            as_of: now,
            bucket,
            rolling: query.rolling.clone(),
            evaluated: rows.len().min(MAX_TOPOLOGY_UNITS),
            truncated: rows.len() > MAX_TOPOLOGY_UNITS,
            revision: None,
            unverified_merge_time: None,
            summary: None,
            buckets: vec![],
            contributors: vec![],
            next_cursor: None,
        };
        if series.truncated {
            if query.cursor.is_some() || query.revision.is_some() {
                return Err(invalid("evidence changed; narrow the window and refresh"));
            }
            return Ok(series);
        }
        rows.sort_unstable_by(|a, b| {
            (a.merged_at, &a.repo, a.pr_number).cmp(&(b.merged_at, &b.repo, b.pr_number))
        });
        let revision = digest(&(&scope, model, &rows))?;
        if query.revision.as_ref().is_some_and(|r| r != &revision) {
            return Err(invalid("evidence changed; refresh the series"));
        }
        let prefix = digest(&(&revision, lo, hi, query.signal, query.samples))?;
        let offset = cursor_offset(query.cursor.as_deref(), &prefix)?;
        series.revision = Some(revision);
        series.unverified_merge_time = Some(rows.partition_point(|r| r.merged_at.is_none()));
        series.summary = Some(sample(&rows, scope.from, scope.to));
        for b in bounds {
            series.buckets.push(QualityBucket {
                is_partial: b.is_partial,
                sample: sample(&rows, b.from, b.to),
                rolling: trailing
                    .map(|d| b.to - d)
                    .filter(|start| *start >= scope.from)
                    .map(|start| sample(&rows, start, b.to)),
            });
        }
        let limit = query.limit.unwrap_or(25);
        let mut page = rows
            .into_iter()
            .filter(|r| r.merged_at.is_some_and(|at| (lo..hi).contains(&at)) && query.includes(r))
            .skip(offset);
        series.contributors = page.by_ref().take(limit).collect();
        if page.next().is_some() {
            series.next_cursor = Some(format!("{prefix}:{}", offset + limit));
        }
        Ok(series)
    }
}
