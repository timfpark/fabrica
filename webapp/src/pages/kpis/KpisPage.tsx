import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { apiClient } from "../../api/client";
import {
  ISSUE_COMPLETION_EVENTS,
  SSE_EVENT_FLEET_UPDATED,
  SSE_EVENT_LIFECYCLE_UPDATED,
  SSE_EVENT_TELEMETRY_EVENT,
} from "../../api/stream";
import { ConwipCapacityBar } from "../../charts/ConwipCapacityBar";
import { PhaseWaitStackedBar } from "../../charts/PhaseWaitStackedBar";
import { formatWindowScopeBadge } from "../../charts/throughputGeometry";
import {
  DataTable,
  dataTableClasses,
  KeyValueList,
  Panel,
  RepoBadge,
  StateNotice,
} from "../../components";
import { cx } from "../../lib/cx";
import { formatDurationMs, formatPercent } from "../../lib/format";
import { useShell } from "../../shell/ShellContext";
import {
  buildKpisScopeKey,
  CONWIP_SSE_DEBOUNCE_MS,
  CONWIP_SSE_MAX_WAIT_MS,
  formatCredits,
  formatInteger,
  formatTokensPerMerge,
  sortEscalations,
  sumEscalations,
} from "./kpiHelpers";
import type { ConwipCapacitySummary, KpisSummaryResponse } from "./kpiHelpers";
import { CiBaselinesPanel } from "./BaselinesPanels";
import { ReviewEffectivenessPanel } from "./ReviewEffectivenessPanel";
import { ThroughputPanel } from "./ThroughputPanel";
import styles from "./KpisPage.module.css";

interface KpisSummaryState {
  readonly key: string;
  readonly summary: KpisSummaryResponse | null;
  readonly error: string | null;
}

interface ConwipCapacityState {
  readonly key: string;
  readonly capacity: ConwipCapacitySummary | null;
  readonly error: string | null;
}

async function fetchKpisSummary(
  repo: string | null,
  agent: string | null,
  from: string,
  to: string,
): Promise<{
  readonly data: KpisSummaryResponse | null;
  readonly notFound: boolean;
  readonly error: string | null;
}> {
  const query: { repo?: string; agent?: string; from?: string; to?: string } = {
    from,
    to,
  };
  if (repo !== null) {
    query.repo = repo;
  }
  if (agent !== null) {
    query.agent = agent;
  }

  try {
    const result = await apiClient.GET("/v1/kpis/summary", {
      params: { query },
    });
    if (result.data !== undefined) {
      return { data: result.data, notFound: false, error: null };
    }
    return {
      data: null,
      notFound: result.response.status === 404,
      error: `Unable to load KPI summary (HTTP ${result.response.status})`,
    };
  } catch {
    return {
      data: null,
      notFound: false,
      error: "Unable to reach /v1/kpis/summary telemetry endpoint",
    };
  }
}

function FollowupsPanel({
  followups,
}: {
  followups: KpisSummaryResponse["followups"];
}) {
  if (!followups) {
    return <Panel title="Stage 7 follow-ups">Unavailable</Panel>;
  }
  const { measured_discoveries, measured_filings, zero_proposal_fraction } =
    followups;
  const rate = (
    total: number,
    mean: number | null | undefined,
    samples: number,
  ) => {
    const perCompletion =
      samples > 0 && mean != null
        ? `${mean.toFixed(2)} per completion`
        : "Rate unavailable";
    return `${formatInteger(total)} total · ${perCompletion} (${formatInteger(samples)} measured)`;
  };
  const zeroShare =
    measured_discoveries > 0 && zero_proposal_fraction != null
      ? formatPercent(zero_proposal_fraction)
      : "Share unavailable";

  return (
    <Panel
      title="Stage 7 follow-ups"
      subtitle={`Parent completions: ${formatInteger(followups.completions)} · Discovery checks: ${formatInteger(followups.skipped_or_failed)} skipped or failed · ${formatInteger(followups.unknown_discoveries)} unknown`}
    >
      <KeyValueList
        items={[
          {
            label: "Proposals",
            value: rate(
              followups.total_proposed,
              followups.mean_proposed,
              measured_discoveries,
            ),
            mono: true,
          },
          {
            label: "Filings",
            value: rate(
              followups.total_filed,
              followups.mean_filed,
              measured_filings,
            ),
            mono: true,
          },
          {
            label: "Zero proposals",
            value: `${formatInteger(followups.zero_proposals)} total · ${zeroShare} (${formatInteger(measured_discoveries)} measured checks)`,
            mono: true,
          },
        ]}
      />
    </Panel>
  );
}

export function KpisPage() {
  const {
    filters,
    getTimeBounds,
    telemetry,
    subscribeToStream,
    subscribeToRefresh,
  } = useShell();

  const currentScopeKey = useMemo(() => buildKpisScopeKey(filters), [filters]);

  const [summaryState, setSummaryState] = useState<KpisSummaryState | null>(
    null,
  );
  const [conwipState, setConwipState] = useState<ConwipCapacityState | null>(
    null,
  );

  const isCurrentScope = summaryState?.key === currentScopeKey;
  const summary = isCurrentScope ? summaryState.summary : null;
  const summaryError = isCurrentScope ? summaryState.error : null;
  const isLoading = !isCurrentScope;

  const isConwipCurrentScope = conwipState?.key === currentScopeKey;
  const conwipCapacity = isConwipCurrentScope ? conwipState.capacity : null;
  const conwipError = isConwipCurrentScope ? conwipState.error : null;
  const isConwipLoading = !isConwipCurrentScope;

  const activeRef = useRef<boolean>(true);
  const requestSeqRef = useRef<number>(0);
  const conwipRequestSeqRef = useRef<number>(0);
  const conwipInFlightRef = useRef<{
    readonly key: string;
    readonly seq: number;
  } | null>(null);
  const conwipPendingRefreshRef = useRef<boolean>(false);
  const conwipDebounceTimerRef = useRef<number | null>(null);
  const conwipMaxWaitTimerRef = useRef<number | null>(null);

  const clearConwipTimers = useCallback((): void => {
    if (conwipDebounceTimerRef.current !== null) {
      window.clearTimeout(conwipDebounceTimerRef.current);
      conwipDebounceTimerRef.current = null;
    }
    if (conwipMaxWaitTimerRef.current !== null) {
      window.clearTimeout(conwipMaxWaitTimerRef.current);
      conwipMaxWaitTimerRef.current = null;
    }
  }, []);

  const refreshLiveConwip = useCallback(async (): Promise<void> => {
    const targetKey = currentScopeKey;
    if (
      conwipInFlightRef.current !== null &&
      conwipInFlightRef.current.key === targetKey
    ) {
      conwipPendingRefreshRef.current = true;
      return;
    }

    let shouldFetch = true;
    while (shouldFetch) {
      shouldFetch = false;
      clearConwipTimers();
      conwipPendingRefreshRef.current = false;
      const conwipSeq = conwipRequestSeqRef.current + 1;
      conwipRequestSeqRef.current = conwipSeq;
      conwipInFlightRef.current = { key: targetKey, seq: conwipSeq };
      const { from, to } = getTimeBounds();

      let result: Awaited<ReturnType<typeof fetchKpisSummary>>;
      try {
        result = await fetchKpisSummary(filters.repo, filters.agent, from, to);
      } finally {
        if (conwipInFlightRef.current?.seq === conwipSeq) {
          conwipInFlightRef.current = null;
        }
      }

      if (!activeRef.current || conwipRequestSeqRef.current !== conwipSeq) {
        return;
      }

      setConwipState((prev) => {
        if (result.data !== null) {
          return {
            key: targetKey,
            capacity: result.data.conwip_capacity ?? null,
            error: null,
          };
        }
        const retainPrevious =
          !result.notFound && prev !== null && prev.key === targetKey;
        return {
          key: targetKey,
          capacity: retainPrevious ? prev.capacity : null,
          error: result.error,
        };
      });

      if (conwipPendingRefreshRef.current) {
        conwipPendingRefreshRef.current = false;
        shouldFetch = true;
      }
    }
  }, [
    clearConwipTimers,
    currentScopeKey,
    filters.repo,
    filters.agent,
    getTimeBounds,
  ]);

  const loadKpis = useCallback(async (): Promise<void> => {
    clearConwipTimers();
    conwipPendingRefreshRef.current = false;
    const requestSeq = requestSeqRef.current + 1;
    requestSeqRef.current = requestSeq;
    const conwipSeq = conwipRequestSeqRef.current + 1;
    conwipRequestSeqRef.current = conwipSeq;
    const targetKey = currentScopeKey;
    conwipInFlightRef.current = { key: targetKey, seq: conwipSeq };
    const { from, to } = getTimeBounds();

    let result: Awaited<ReturnType<typeof fetchKpisSummary>>;
    try {
      result = await fetchKpisSummary(filters.repo, filters.agent, from, to);
    } finally {
      if (conwipInFlightRef.current?.seq === conwipSeq) {
        conwipInFlightRef.current = null;
      }
    }

    if (!activeRef.current) {
      return;
    }
    if (requestSeqRef.current === requestSeq) {
      setSummaryState((prev) => {
        if (result.data !== null) {
          return {
            key: targetKey,
            summary: result.data,
            error: null,
          };
        }
        const retainPrevious =
          !result.notFound && prev !== null && prev.key === targetKey;
        return {
          key: targetKey,
          summary: retainPrevious ? prev.summary : null,
          error: result.error,
        };
      });
    }
    if (conwipRequestSeqRef.current === conwipSeq) {
      setConwipState((prev) => {
        if (result.data !== null) {
          return {
            key: targetKey,
            capacity: result.data.conwip_capacity ?? null,
            error: null,
          };
        }
        const retainPrevious =
          !result.notFound && prev !== null && prev.key === targetKey;
        return {
          key: targetKey,
          capacity: retainPrevious ? prev.capacity : null,
          error: result.error,
        };
      });
      if (conwipPendingRefreshRef.current) {
        conwipPendingRefreshRef.current = false;
        void refreshLiveConwip();
      }
    }
  }, [
    clearConwipTimers,
    currentScopeKey,
    filters.repo,
    filters.agent,
    getTimeBounds,
    refreshLiveConwip,
  ]);

  useEffect(() => {
    activeRef.current = true;
    void loadKpis();
    return () => {
      activeRef.current = false;
      requestSeqRef.current += 1;
      conwipRequestSeqRef.current += 1;
      conwipInFlightRef.current = null;
      conwipPendingRefreshRef.current = false;
      clearConwipTimers();
    };
  }, [loadKpis, clearConwipTimers]);

  useEffect(() => {
    return subscribeToRefresh((reason) => {
      if (reason === "initial" || reason === "scope_change") {
        return;
      }
      void loadKpis();
    });
  }, [subscribeToRefresh, loadKpis]);

  useEffect(() => {
    let completionTimer: number | undefined;
    const flushConwipRefresh = (): void => {
      clearConwipTimers();
      void refreshLiveConwip();
    };

    const scheduleConwipRefresh = (): void => {
      if (conwipDebounceTimerRef.current !== null) {
        window.clearTimeout(conwipDebounceTimerRef.current);
      }
      conwipDebounceTimerRef.current = window.setTimeout(
        flushConwipRefresh,
        CONWIP_SSE_DEBOUNCE_MS,
      );
      if (conwipMaxWaitTimerRef.current === null) {
        conwipMaxWaitTimerRef.current = window.setTimeout(
          flushConwipRefresh,
          CONWIP_SSE_MAX_WAIT_MS,
        );
      }
    };

    const unsubscribe = subscribeToStream((frame) => {
      if (frame.type === SSE_EVENT_TELEMETRY_EVENT) {
        const { record } = frame.data;
        if (
          completionTimer === undefined &&
          ISSUE_COMPLETION_EVENTS.has(record.event) &&
          (filters.repo === null || record.repo === filters.repo) &&
          (filters.agent === null ||
            record.agent === filters.agent ||
            record.event === "issue.completed_reconciled")
        ) {
          completionTimer = window.setTimeout(() => {
            completionTimer = undefined;
            void loadKpis();
          }, CONWIP_SSE_DEBOUNCE_MS);
        }
        return;
      }
      if (frame.type === SSE_EVENT_FLEET_UPDATED) {
        if (filters.repo !== null && frame.data.agent.repo !== filters.repo) {
          return;
        }
        scheduleConwipRefresh();
        return;
      }
      if (frame.type === SSE_EVENT_LIFECYCLE_UPDATED) {
        if (
          filters.repo !== null &&
          frame.data.lifecycle.repo !== filters.repo
        ) {
          return;
        }
        scheduleConwipRefresh();
      }
    });

    return () => {
      unsubscribe();
      window.clearTimeout(completionTimer);
      clearConwipTimers();
    };
  }, [
    subscribeToStream,
    filters.repo,
    filters.agent,
    loadKpis,
    refreshLiveConwip,
    clearConwipTimers,
  ]);

  const handleRetry = useCallback(() => {
    setSummaryState((prev) =>
      prev !== null && prev.key === currentScopeKey && prev.summary !== null
        ? { ...prev, error: null }
        : null,
    );
    setConwipState((prev) =>
      prev !== null && prev.key === currentScopeKey && prev.capacity !== null
        ? { ...prev, error: null }
        : null,
    );
    void loadKpis();
    void telemetry.refresh();
  }, [currentScopeKey, loadKpis, telemetry]);

  const handleConwipRetry = useCallback(() => {
    setConwipState((prev) =>
      prev !== null && prev.key === currentScopeKey && prev.capacity !== null
        ? { ...prev, error: null }
        : null,
    );
    void refreshLiveConwip();
  }, [currentScopeKey, refreshLiveConwip]);

  const sortedEscalations = useMemo(
    () =>
      summary !== null ? sortEscalations(summary.escalations_by_reason) : [],
    [summary],
  );
  const totalEscalations = useMemo(
    () =>
      summary !== null ? sumEscalations(summary.escalations_by_reason) : 0,
    [summary],
  );
  const windowScopeBadge = useMemo(
    () => formatWindowScopeBadge(filters),
    [filters],
  );

  return (
    <div className={styles["page"]}>
      <header className={styles["header"]}>
        <div>
          <h1 className={styles["title"]}>Factory Metrics</h1>
          <p className={styles["description"]}>
            {filters.repo !== null ? (
              <>
                <span>Scoped to</span>
                <RepoBadge repo={filters.repo} />
              </>
            ) : (
              <span>Aggregated across all repositories</span>
            )}
            {filters.agent !== null ? (
              <span>{`· Agent slice: ${filters.agent}`}</span>
            ) : null}
          </p>
        </div>
      </header>

      <section
        className={cx(styles["bandSection"], styles["liveBandSection"])}
        aria-label="Live Floor Capacity"
        data-testid="kpis-band-1"
      >
        <div className={styles["bandHeader"]}>
          <h2 className={styles["bandTitle"]}>Live Floor Capacity</h2>
          <span className={styles["liveBadge"]} data-testid="band1-live-badge">
            <span className={styles["liveDot"]} aria-hidden="true" />
            Live · right now
          </span>
        </div>

        {filters.agent !== null ? (
          <p
            className={styles["scopeNote"]}
            data-testid="band1-agent-scope-note"
          >
            {`Floor capacity is repository-scoped; Band 2–3 metrics are filtered to ${filters.agent}`}
          </p>
        ) : null}

        <Panel
          title="CONWIP Utilization"
          subtitle="Live repository-wide active slots partitioned into In Flight, Held by Human Merge, and Free capacity (Escalated issues do not consume CONWIP slots)"
        >
          {isConwipLoading ? (
            <StateNotice
              kind="loading"
              title="Loading live floor capacity"
              description="Fetching repository-scoped CONWIP utilization from /v1/kpis/summary."
            />
          ) : conwipCapacity === null && conwipError !== null ? (
            <StateNotice
              kind="error"
              title="Unable to load live floor capacity"
              description={conwipError}
              {...(summary !== null ? { onRetry: handleConwipRetry } : {})}
            />
          ) : conwipCapacity !== null ? (
            <div className={styles["sectionStack"]}>
              {conwipError !== null ? (
                <StateNotice
                  kind="error"
                  title="Live floor capacity refresh failed"
                  description={conwipError}
                  onRetry={handleConwipRetry}
                />
              ) : null}
              <ConwipCapacityBar
                capacity={conwipCapacity}
                activeRepo={filters.repo}
              />
            </div>
          ) : (
            <StateNotice
              kind="empty"
              title="Live floor capacity unavailable"
              description="CONWIP capacity telemetry was not included in this /v1/kpis/summary response."
            />
          )}
        </Panel>
      </section>

      {isLoading ? (
        <StateNotice
          kind="loading"
          title="Loading engineering KPIs"
          description="Fetching throughput, phase-wait distributions, escalations, and AI spend from /v1/kpis/summary."
        />
      ) : summary === null && summaryError !== null ? (
        <StateNotice
          kind="error"
          title="Unable to load engineering KPIs"
          description={summaryError}
          onRetry={handleRetry}
        />
      ) : summary !== null ? (
        <>
          {summaryError !== null ? (
            <StateNotice
              kind="error"
              title="KPI summary refresh failed"
              description={summaryError}
              onRetry={handleRetry}
            />
          ) : null}

          <section
            className={styles["metricsGrid"]}
            aria-label="Key engineering metrics"
          >
            <div className={styles["metricCard"]} data-testid="kpi-merged-prs">
              <span className={styles["metricLabel"]}>Merged PRs</span>
              <span className={styles["metricValue"]}>
                {formatInteger(summary.merged_prs)}
              </span>
              <span className={styles["metricSubtext"]}>
                {`${formatInteger(summary.human_merged_prs)} human-merged`}
              </span>
            </div>

            <div className={styles["metricCard"]} data-testid="kpi-lead-time">
              <span className={styles["metricLabel"]}>Lead Time (p50)</span>
              <span className={styles["metricValue"]}>
                {formatDurationMs(summary.lead_time_ms.p50_ms)}
              </span>
              <span className={styles["metricSubtext"]}>
                {`p90 ${formatDurationMs(summary.lead_time_ms.p90_ms)}`}
              </span>
            </div>

            <div className={styles["metricCard"]} data-testid="kpi-cycle-time">
              <span className={styles["metricLabel"]}>Cycle Time (p50)</span>
              <span className={styles["metricValue"]}>
                {formatDurationMs(summary.cycle_time_ms.p50_ms)}
              </span>
              <span className={styles["metricSubtext"]}>
                {`p90 ${formatDurationMs(summary.cycle_time_ms.p90_ms)}`}
              </span>
            </div>

            <div className={styles["metricCard"]} data-testid="kpi-ai-credits">
              <span className={styles["metricLabel"]}>Total AI Credits</span>
              <span className={styles["metricValue"]}>
                {formatCredits(summary.total_ai_credits)}
              </span>
              <span className={styles["metricSubtext"]}>
                {`${formatCredits(summary.credits_per_merge)} / merge`}
              </span>
            </div>

            <div
              className={styles["metricCard"]}
              data-testid="kpi-tokens-per-merge"
            >
              <span className={styles["metricLabel"]}>Tokens / Merge</span>
              <span className={styles["metricValue"]}>
                {formatTokensPerMerge(summary.tokens_per_merge)}
              </span>
              <span className={styles["metricSubtext"]}>
                {`${formatInteger(summary.active_conwip)} active CONWIP`}
              </span>
            </div>

            <div
              className={styles["metricCard"]}
              data-testid="kpi-escalations-total"
            >
              <span className={styles["metricLabel"]}>Escalations</span>
              <span className={styles["metricValue"]}>
                {formatInteger(totalEscalations)}
              </span>
              <span className={styles["metricSubtext"]}>
                {`${sortedEscalations.length} ${sortedEscalations.length === 1 ? "reason" : "reasons"}`}
              </span>
            </div>
          </section>
        </>
      ) : null}

      <section
        className={styles["bandSection"]}
        aria-label="Throughput & Delivery Flow"
        data-testid="kpis-band-2"
      >
        <div className={styles["bandHeader"]}>
          <h2 className={styles["bandTitle"]}>Throughput & Delivery Flow</h2>
          <span
            className={styles["windowBadge"]}
            data-testid="band2-window-badge"
          >
            {windowScopeBadge}
          </span>
        </div>

        <ThroughputPanel />

        {summary !== null ? (
          <>
            <Panel
              title="Lead Time & Cycle Time"
              subtitle="Wall-clock delivery percentiles across merged pull requests"
              flush
            >
              <DataTable caption="Lead time and cycle time duration distributions">
                <thead>
                  <tr>
                    <th scope="col">Metric</th>
                    <th scope="col" className={dataTableClasses.numeric}>
                      Samples
                    </th>
                    <th scope="col" className={dataTableClasses.numeric}>
                      Mean
                    </th>
                    <th scope="col" className={dataTableClasses.numeric}>
                      p50
                    </th>
                    <th scope="col" className={dataTableClasses.numeric}>
                      p90
                    </th>
                    <th scope="col" className={dataTableClasses.numeric}>
                      p95
                    </th>
                  </tr>
                </thead>
                <tbody>
                  <tr>
                    <td>Lead time (issue created to merge)</td>
                    <td className={dataTableClasses.numeric}>
                      {formatInteger(summary.lead_time_ms.count)}
                    </td>
                    <td className={dataTableClasses.numeric}>
                      {formatDurationMs(summary.lead_time_ms.mean_ms)}
                    </td>
                    <td className={dataTableClasses.numeric}>
                      {formatDurationMs(summary.lead_time_ms.p50_ms)}
                    </td>
                    <td className={dataTableClasses.numeric}>
                      {formatDurationMs(summary.lead_time_ms.p90_ms)}
                    </td>
                    <td className={dataTableClasses.numeric}>
                      {formatDurationMs(summary.lead_time_ms.p95_ms)}
                    </td>
                  </tr>
                  <tr>
                    <td>Cycle time (claim to merge)</td>
                    <td className={dataTableClasses.numeric}>
                      {formatInteger(summary.cycle_time_ms.count)}
                    </td>
                    <td className={dataTableClasses.numeric}>
                      {formatDurationMs(summary.cycle_time_ms.mean_ms)}
                    </td>
                    <td className={dataTableClasses.numeric}>
                      {formatDurationMs(summary.cycle_time_ms.p50_ms)}
                    </td>
                    <td className={dataTableClasses.numeric}>
                      {formatDurationMs(summary.cycle_time_ms.p90_ms)}
                    </td>
                    <td className={dataTableClasses.numeric}>
                      {formatDurationMs(summary.cycle_time_ms.p95_ms)}
                    </td>
                  </tr>
                </tbody>
              </DataTable>
            </Panel>

            <Panel
              title="Phase-Wait Breakdown"
              subtitle="Per-issue 8-bucket additive means and cumulative totals across merged issues with reconciled phase telemetry"
            >
              <PhaseWaitStackedBar
                breakdown={summary.phase_breakdown}
                mergedPrs={summary.merged_prs}
              />
            </Panel>
          </>
        ) : null}
      </section>

      <section
        className={styles["bandSection"]}
        aria-label="Quality, Cost & CI Health"
        data-testid="kpis-band-3"
      >
        <div className={styles["bandHeader"]}>
          <h2 className={styles["bandTitle"]}>Quality, Cost & CI Health</h2>
          <span
            className={styles["windowBadge"]}
            data-testid="band3-window-badge"
          >
            {windowScopeBadge}
          </span>
        </div>

        {summary !== null && <FollowupsPanel followups={summary.followups} />}

        {summary !== null ? (
          <Panel
            title="Escalations & AI Spend"
            subtitle="Escalation breakdown by reason and AI resource utilization"
          >
            <div className={styles["sectionStack"]}>
              <div>
                <h3 className={styles["subheading"]}>AI Spend</h3>
                <KeyValueList
                  items={[
                    {
                      label: "Total AI credits",
                      value: formatCredits(summary.total_ai_credits),
                      mono: true,
                    },
                    {
                      label: "Credits per merge",
                      value: formatCredits(summary.credits_per_merge),
                      mono: true,
                    },
                    {
                      label: "Tokens per merge",
                      value: formatTokensPerMerge(summary.tokens_per_merge),
                      mono: true,
                    },
                  ]}
                />
              </div>

              <div>
                <h3 className={styles["subheading"]}>Escalations by reason</h3>
                {sortedEscalations.length === 0 ? (
                  <StateNotice
                    kind="empty"
                    title="No escalations recorded"
                    description="Zero human escalations were logged for this scope and time window."
                  />
                ) : (
                  <DataTable caption="Escalation counts grouped by reason">
                    <thead>
                      <tr>
                        <th scope="col">Reason</th>
                        <th scope="col" className={dataTableClasses.numeric}>
                          Count
                        </th>
                      </tr>
                    </thead>
                    <tbody>
                      {sortedEscalations.map((item) => (
                        <tr key={item.reason}>
                          <td>
                            <span className={styles["reasonCode"]}>
                              {item.reason}
                            </span>
                          </td>
                          <td className={dataTableClasses.numeric}>
                            {formatInteger(item.count)}
                          </td>
                        </tr>
                      ))}
                    </tbody>
                  </DataTable>
                )}
              </div>
            </div>
          </Panel>
        ) : null}

        <ReviewEffectivenessPanel />
        <CiBaselinesPanel />
      </section>
    </div>
  );
}
