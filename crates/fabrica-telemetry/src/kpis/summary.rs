use super::attribution::{Merge, RunnerMerges};
use super::phases::PhaseSamples;
use super::{KpisQueryService, normalize_filter};
use crate::lifecycle_queries;
use crate::merges::{MergedPrKey, MergedPrs};
use chrono::{DateTime, Utc};
use fabrica_core::telemetry::{LogRecord, events};
use fabrica_core::telemetry_api::{
    IssueLifecycleSummary, KpisSummaryResponse, TelemetryStore, TelemetryStoreError, TimeRangeQuery,
};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

const KPI_EVENT_NAMES: &[&str] = &[
    events::ISSUE_COMPLETED,
    events::COPILOT_COMPLETED,
    events::ESCALATION_TRIGGERED,
    events::PR_MERGED,
    events::PR_MERGED_RECONCILED,
    events::BACKLOG_ROW_MALFORMED,
    events::BACKLOG_PREREQUISITE_ANOMALY,
];

impl<S: TelemetryStore + ?Sized> KpisQueryService<S> {
    /// Computes engineering system KPIs across one or all repositories and optionally sliced
    /// to a single `agent` over an optional `[from, to]` inclusive time window.
    pub async fn get_kpis_summary(
        &self,
        query: &TimeRangeQuery,
        now: DateTime<Utc>,
    ) -> Result<KpisSummaryResponse, TelemetryStoreError> {
        if let (Some(from), Some(to)) = (query.from, query.to)
            && from > to
        {
            return Err(TelemetryStoreError::Validation(
                "`from` must not be later than `to`".to_string(),
            ));
        }

        let repo = normalize_filter(query.repo.as_deref());
        let agent = normalize_filter(query.agent.as_deref());
        let effective_query = TimeRangeQuery {
            repo: repo.map(ToString::to_string),
            agent: agent.map(ToString::to_string),
            from: query.from,
            to: query.to,
        };

        let raw_events = self
            .store
            .list_events_by_names(KPI_EVENT_NAMES, &effective_query)
            .await?;

        let merged = lifecycle_queries::merged(&*self.store, effective_query.clone()).await?;
        let followups =
            crate::followups::summary(&*self.store, &effective_query, &raw_events, &merged).await?;

        let mut totals = WindowTotals::default();
        for stored in &raw_events {
            totals.record_event(&stored.record);
        }
        let mut phases = PhaseSamples::default();
        for lc in &merged {
            phases.record(lc, self.resolve_lifecycle_phases(lc, now).await?);
        }
        let phase_breakdown = phases.breakdown(&*self.store).await?;

        // An unsliced event read already includes all runner evidence for the repository.
        if agent.is_some() || query.from.is_some() || query.to.is_some() {
            totals
                .runners
                .complete(&*self.store, merged.iter().map(Merge::from))
                .await?;
        }
        for lc in &merged {
            totals.record_lifecycle(lc);
        }
        let live = self.live_capacity(repo, agent, now).await?;
        let human_merged_prs = totals.merges.count_subset(totals.human);
        let merged_prs = totals.merges.count();
        let usage = totals
            .usage
            .unwrap_or_else(|| Usage::from_lifecycles(&merged));
        let (credits_per_merge, tokens_per_merge) = usage.per_merge(merged_prs);

        Ok(KpisSummaryResponse {
            followups,
            merged_prs,
            human_merged_prs,
            lead_time_ms: phases.lead_time(),
            cycle_time_ms: phases.cycle_time(),
            phase_breakdown,
            active_work: live.active_work,
            escalations_by_reason: totals.escalations_by_reason,
            total_ai_credits: usage.credits,
            credits_per_merge,
            tokens_per_merge,
            active_conwip: live.active_conwip,
            conwip_capacity: live.conwip_capacity,
            backlog_row_malformed_count: totals.backlog_row_malformed_count,
            backlog_prerequisite_anomaly_count: totals.backlog_prerequisite_anomaly_count,
        })
    }
}

#[derive(Default)]
struct WindowTotals {
    merges: MergedPrs,
    human: BTreeSet<MergedPrKey>,
    runners: RunnerMerges,
    usage: Option<Usage>,
    escalations_by_reason: BTreeMap<String, u64>,
    backlog_row_malformed_count: u64,
    backlog_prerequisite_anomaly_count: u64,
}

impl WindowTotals {
    fn record_event(&mut self, rec: &LogRecord) {
        match rec.event.as_str() {
            events::COPILOT_COMPLETED => {
                // Even an unmeasured completion disables the lifecycle fallback.
                let usage = crate::copilot_usage::decode(&rec.fields);
                self.usage.get_or_insert_default().add(
                    usage.ai_credits.unwrap_or_default(),
                    usage.input_tokens.unwrap_or_default(),
                    usage.output_tokens.unwrap_or_default(),
                );
            }
            events::ESCALATION_TRIGGERED => {
                let reason = extract_escalation_reason(&rec.fields);
                *self.escalations_by_reason.entry(reason).or_default() += 1;
            }
            events::PR_MERGED => {
                self.merges
                    .record(MergedPrKey::from_event(rec), rec.pr_number);
                self.runners.record(rec);
            }
            events::PR_MERGED_RECONCILED => {
                let key = MergedPrKey::from_event(rec);
                self.merges.record(key.clone(), rec.pr_number);
                self.human.insert(key);
            }
            events::BACKLOG_ROW_MALFORMED => {
                self.backlog_row_malformed_count =
                    self.backlog_row_malformed_count.saturating_add(1);
            }
            events::BACKLOG_PREREQUISITE_ANOMALY => {
                self.backlog_prerequisite_anomaly_count =
                    self.backlog_prerequisite_anomaly_count.saturating_add(1);
            }
            _ => {}
        }
    }

    fn record_lifecycle(&mut self, lc: &IssueLifecycleSummary) {
        let key = MergedPrKey::Issue(lc.repo.clone(), lc.issue_number);
        self.merges.record(key.clone(), lc.pr_number);
        if self.runners.is_human(&Merge::from(lc)) {
            self.human.insert(key);
        }
    }
}

#[derive(Default)]
struct Usage {
    credits: f64,
    tokens: u64,
}

impl Usage {
    fn add(&mut self, credits: f64, input: u64, output: u64) {
        self.credits += credits;
        self.tokens = self.tokens.saturating_add(input).saturating_add(output);
    }

    fn from_lifecycles(merged: &[IssueLifecycleSummary]) -> Self {
        let mut usage = Self::default();
        for lc in merged {
            usage.add(
                lc.total_ai_credits,
                lc.total_input_tokens,
                lc.total_output_tokens,
            );
        }
        usage
    }

    #[allow(clippy::cast_precision_loss)]
    fn per_merge(&self, merged: u64) -> (Option<f64>, Option<f64>) {
        if merged == 0 {
            return (None, None);
        }
        let denom = merged as f64;
        (Some(self.credits / denom), Some(self.tokens as f64 / denom))
    }
}

fn extract_escalation_reason(fields: &serde_json::Map<String, Value>) -> String {
    fields
        .get("reason_code")
        .or_else(|| fields.get("reason"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown")
        .to_string()
}
