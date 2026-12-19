use super::attribution::{Merge, RunnerMerges};
use super::{KpisQueryService, normalize_filter};
use chrono::{DateTime, Duration, Utc};
use fabrica_core::telemetry_api::{
    DEFAULT_THROUGHPUT_WINDOW_DAYS, TelemetryStore, TelemetryStoreError, ThroughputQuery,
    ThroughputSeriesResponse, build_throughput_series, default_throughput_bucket,
    validate_throughput_bucket_count,
};

impl<S: TelemetryStore + ?Sized> KpisQueryService<S> {
    /// Computes server-side UTC time-bucketed merge throughput (`GET /v1/kpis/throughput`)
    /// per ADR 0018 §3.2, with deterministic default bucket selection, contiguous zero-filling,
    /// `is_partial` boundary flags, exact elapsed-window rates, and autonomous vs. human-merge
    /// classification aligned with [`Self::get_kpis_summary`].
    pub async fn get_kpis_throughput(
        &self,
        query: &ThroughputQuery,
        now: DateTime<Utc>,
    ) -> Result<ThroughputSeriesResponse, TelemetryStoreError> {
        let to = query.to.unwrap_or(now);
        let from = match query.from {
            Some(from) => from,
            None => to
                .checked_sub_signed(Duration::days(DEFAULT_THROUGHPUT_WINDOW_DAYS))
                .ok_or_else(|| {
                    TelemetryStoreError::Validation(format!(
                        "`to` timestamp is too close to the minimum representable UTC timestamp \
                         for the default {DEFAULT_THROUGHPUT_WINDOW_DAYS}-day lookback window"
                    ))
                })?,
        };
        if from > to {
            return Err(TelemetryStoreError::Validation(
                "`from` must not be later than `to`".to_string(),
            ));
        }

        let unit = query
            .bucket
            .unwrap_or_else(|| default_throughput_bucket(from, to));
        validate_throughput_bucket_count(from, to, unit)?;

        let repo = normalize_filter(query.repo.as_deref());
        let agent = normalize_filter(query.agent.as_deref());

        let records = self
            .store
            .list_merged_issue_throughput_records(repo, agent, query.workflow.as_ref(), from, to)
            .await?;

        let mut runners = RunnerMerges::default();
        runners
            .complete(&*self.store, records.iter().map(Merge::from))
            .await?;
        let samples: Vec<_> = records
            .iter()
            .map(|row| (row.effective_merged_at, runners.is_human(&Merge::from(row))))
            .collect();
        build_throughput_series(from, to, Some(unit), &samples)
    }
}
