import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { apiClient } from "../../api/client";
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
import { formatDurationMs } from "../../lib/format";
import { useShell } from "../../shell/ShellContext";
import {
  buildKpisScopeKey,
  formatCredits,
  formatInteger,
  formatTokensPerMerge,
  sortEscalations,
  sumEscalations,
} from "./kpiHelpers";
import type { KpisSummaryResponse } from "./kpiHelpers";
import { CiBaselinesPanel } from "./BaselinesPanels";
import { ReviewEffectivenessPanel } from "./ReviewEffectivenessPanel";
import { ThroughputPanel } from "./ThroughputPanel";
import styles from "./KpisPage.module.css";

interface KpisSummaryState {
  readonly key: string;
  readonly summary: KpisSummaryResponse | null;
  readonly error: string | null;
}

async function fetchKpisSummary(
  repo: string | null,
  agent: string | null,
  from: string,
  to: string,
): Promise<{
  readonly data: KpisSummaryResponse | null;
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
      return { data: result.data, error: null };
    }
    return {
      data: null,
      error: `Unable to load KPI summary (HTTP ${result.response.status})`,
    };
  } catch {
    return {
      data: null,
      error: "Unable to reach /v1/kpis/summary telemetry endpoint",
    };
  }
}

export function KpisPage() {
  const { filters, getTimeBounds, telemetry, subscribeToRefresh } = useShell();

  const currentScopeKey = useMemo(() => buildKpisScopeKey(filters), [filters]);

  const [summaryState, setSummaryState] = useState<KpisSummaryState | null>(
    null,
  );

  const isCurrentScope = summaryState?.key === currentScopeKey;
  const summary = isCurrentScope ? summaryState.summary : null;
  const summaryError = isCurrentScope ? summaryState.error : null;
  const isLoading = !isCurrentScope;

  const activeRef = useRef<boolean>(true);
  const requestSeqRef = useRef<number>(0);

  const loadKpis = useCallback((): Promise<void> => {
    const requestSeq = requestSeqRef.current + 1;
    requestSeqRef.current = requestSeq;
    const targetKey = currentScopeKey;
    const { from, to } = getTimeBounds();
    return fetchKpisSummary(filters.repo, filters.agent, from, to).then(
      (result) => {
        if (!activeRef.current || requestSeqRef.current !== requestSeq) {
          return;
        }
        setSummaryState((prev) => {
          if (result.data !== null) {
            return {
              key: targetKey,
              summary: result.data,
              error: null,
            };
          }
          const isSameKey = prev !== null && prev.key === targetKey;
          return {
            key: targetKey,
            summary: isSameKey ? prev.summary : null,
            error: result.error,
          };
        });
      },
    );
  }, [currentScopeKey, filters.repo, filters.agent, getTimeBounds]);

  useEffect(() => {
    activeRef.current = true;
    void loadKpis();
    return () => {
      activeRef.current = false;
      requestSeqRef.current += 1;
    };
  }, [loadKpis]);

  useEffect(() => {
    return subscribeToRefresh((reason) => {
      if (reason === "initial" || reason === "scope_change") {
        return;
      }
      void loadKpis();
    });
  }, [subscribeToRefresh, loadKpis]);

  const handleRetry = useCallback(() => {
    setSummaryState((prev) =>
      prev !== null && prev.key === currentScopeKey && prev.summary !== null
        ? { ...prev, error: null }
        : null,
    );
    void loadKpis();
    void telemetry.refresh();
  }, [currentScopeKey, loadKpis, telemetry]);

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
          <h1 className={styles["title"]}>Engineering KPIs & Baselines</h1>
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
    </div>
  );
}
