import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { apiClient } from "../../api/client";
import { PhaseWaitStackedBar } from "../../charts/PhaseWaitStackedBar";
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
  computeAutonomousMergedPrs,
  formatCredits,
  formatInteger,
  formatTokensPerMerge,
  sortEscalations,
  sumEscalations,
} from "./kpiHelpers";
import type { KpisSummaryResponse, LocksHealthResponse } from "./kpiHelpers";
import { CiBaselinesPanel, CommandBaselinesPanel } from "./BaselinesPanels";
import { ReviewEffectivenessPanel } from "./ReviewEffectivenessPanel";
import styles from "./KpisPage.module.css";

interface KpisSnapshotResult {
  readonly summary: KpisSummaryResponse | null;
  readonly summaryError: string | null;
  readonly locksHealth: LocksHealthResponse | null;
  readonly locksError: string | null;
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

async function fetchLocksHealth(
  repo: string | null,
  from: string,
  to: string,
): Promise<{
  readonly data: LocksHealthResponse | null;
  readonly error: string | null;
}> {
  // Lock health is repository-scoped per ADR 0007 / Issue #68 — never pass `agent`.
  const query: { repo?: string; from?: string; to?: string } = {
    from,
    to,
  };
  if (repo !== null) {
    query.repo = repo;
  }

  try {
    const result = await apiClient.GET("/v1/locks/health", {
      params: { query },
    });
    if (result.data !== undefined) {
      return { data: result.data, error: null };
    }
    return {
      data: null,
      error: `Unable to load lock health (HTTP ${result.response.status})`,
    };
  } catch {
    return {
      data: null,
      error: "Unable to reach /v1/locks/health telemetry endpoint",
    };
  }
}

async function fetchKpisSnapshot(
  repo: string | null,
  agent: string | null,
  from: string,
  to: string,
): Promise<KpisSnapshotResult> {
  const [summaryResult, locksResult] = await Promise.all([
    fetchKpisSummary(repo, agent, from, to),
    fetchLocksHealth(repo, from, to),
  ]);

  return {
    summary: summaryResult.data,
    summaryError: summaryResult.error,
    locksHealth: locksResult.data,
    locksError: locksResult.error,
  };
}

export function KpisPage() {
  const { filters, getTimeBounds, telemetry, subscribeToRefresh } = useShell();

  const [summary, setSummary] = useState<KpisSummaryResponse | null>(null);
  const [summaryError, setSummaryError] = useState<string | null>(null);
  const [locksHealth, setLocksHealth] = useState<LocksHealthResponse | null>(
    null,
  );
  const [locksError, setLocksError] = useState<string | null>(null);
  const [isLoading, setIsLoading] = useState<boolean>(true);

  const activeRef = useRef<boolean>(true);
  const requestSeqRef = useRef<number>(0);

  const applySnapshot = useCallback(
    (requestSeq: number, snapshot: KpisSnapshotResult): void => {
      if (!activeRef.current || requestSeqRef.current !== requestSeq) {
        return;
      }
      if (snapshot.summary !== null) {
        setSummary(snapshot.summary);
      }
      setSummaryError(snapshot.summaryError);
      if (snapshot.locksHealth !== null) {
        setLocksHealth(snapshot.locksHealth);
      }
      setLocksError(snapshot.locksError);
      setIsLoading(false);
    },
    [],
  );

  const loadKpis = useCallback((): Promise<void> => {
    const requestSeq = requestSeqRef.current + 1;
    requestSeqRef.current = requestSeq;
    const { from, to } = getTimeBounds();
    return fetchKpisSnapshot(filters.repo, filters.agent, from, to).then(
      (snapshot) => {
        applySnapshot(requestSeq, snapshot);
      },
    );
  }, [filters.repo, filters.agent, getTimeBounds, applySnapshot]);

  useEffect(() => {
    activeRef.current = true;
    void loadKpis();
    return () => {
      activeRef.current = false;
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
    setIsLoading(true);
    void loadKpis();
    void telemetry.refresh();
  }, [loadKpis, telemetry]);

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
  const autonomousMerges = useMemo(
    () => (summary !== null ? computeAutonomousMergedPrs(summary) : 0),
    [summary],
  );

  const bothFailed =
    summary === null &&
    locksHealth === null &&
    summaryError !== null &&
    locksError !== null;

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

      {isLoading && summary === null && locksHealth === null ? (
        <StateNotice
          kind="loading"
          title="Loading engineering KPIs"
          description="Fetching throughput, phase-wait distributions, lock health, and AI spend from /v1/kpis/summary and /v1/locks/health."
        />
      ) : bothFailed ? (
        <StateNotice
          kind="error"
          title="Unable to load engineering KPIs"
          description={`${summaryError}. ${locksError}.`}
          onRetry={handleRetry}
        />
      ) : (
        <>
          {summary !== null ? (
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
                <div
                  className={styles["metricCard"]}
                  data-testid="kpi-merged-prs"
                >
                  <span className={styles["metricLabel"]}>Merged PRs</span>
                  <span className={styles["metricValue"]}>
                    {formatInteger(summary.merged_prs)}
                  </span>
                  <span className={styles["metricSubtext"]}>
                    {`${formatInteger(summary.human_merged_prs)} human-merged`}
                  </span>
                </div>

                <div
                  className={styles["metricCard"]}
                  data-testid="kpi-lead-time"
                >
                  <span className={styles["metricLabel"]}>Lead Time (p50)</span>
                  <span className={styles["metricValue"]}>
                    {formatDurationMs(summary.lead_time_ms.p50_ms)}
                  </span>
                  <span className={styles["metricSubtext"]}>
                    {`p90 ${formatDurationMs(summary.lead_time_ms.p90_ms)}`}
                  </span>
                </div>

                <div
                  className={styles["metricCard"]}
                  data-testid="kpi-cycle-time"
                >
                  <span className={styles["metricLabel"]}>
                    Cycle Time (p50)
                  </span>
                  <span className={styles["metricValue"]}>
                    {formatDurationMs(summary.cycle_time_ms.p50_ms)}
                  </span>
                  <span className={styles["metricSubtext"]}>
                    {`p90 ${formatDurationMs(summary.cycle_time_ms.p90_ms)}`}
                  </span>
                </div>

                <div
                  className={styles["metricCard"]}
                  data-testid="kpi-ai-credits"
                >
                  <span className={styles["metricLabel"]}>
                    Total AI Credits
                  </span>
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

              <Panel
                title="Throughput & Lead / Cycle Time"
                subtitle="Merged pull requests and wall-clock delivery percentiles"
                actions={
                  <div className={styles["throughputBadges"]}>
                    <span className={styles["badge"]}>
                      {`${formatInteger(autonomousMerges)} autonomous`}
                    </span>
                    <span
                      className={cx(styles["badge"], styles["badgeHighlight"])}
                    >
                      {`${formatInteger(summary.human_merged_prs)} human-merged`}
                    </span>
                  </div>
                }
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
                subtitle="Per-issue 7-bucket additive means and cumulative totals across merged issues with reconciled phase telemetry (in-flight work surfaced separately)"
              >
                <PhaseWaitStackedBar
                  breakdown={summary.phase_breakdown}
                  mergedPrs={summary.merged_prs}
                  activeWork={summary.active_work}
                />
              </Panel>
            </>
          ) : summaryError !== null ? (
            <StateNotice
              kind="error"
              title="Unable to load KPI summary"
              description={summaryError}
              onRetry={handleRetry}
            />
          ) : null}

          <div className={styles["twoColumnGrid"]}>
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
                    <h3 className={styles["subheading"]}>
                      Escalations by reason
                    </h3>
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
                            <th
                              scope="col"
                              className={dataTableClasses.numeric}
                            >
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

            <Panel
              title="Backlog Lock Health"
              subtitle="Atomic refs/fabrica/locks/backlog lease contention, hold times, and conflict retries"
              actions={
                <span className={cx(styles["badge"], styles["badgeScope"])}>
                  {filters.repo !== null
                    ? `Repo: ${filters.repo}`
                    : "All repositories"}
                </span>
              }
            >
              <div className={styles["sectionStack"]}>
                {filters.agent !== null ? (
                  <p
                    className={styles["scopeNotice"]}
                    data-testid="lock-health-scope-note"
                  >
                    {`Lock health is repository-scoped and not sliced by agent (${filters.agent}).`}
                  </p>
                ) : null}

                {locksError !== null && locksHealth === null ? (
                  <StateNotice
                    kind="error"
                    title="Unable to load lock health"
                    description={locksError}
                    onRetry={handleRetry}
                  />
                ) : locksHealth !== null ? (
                  <>
                    {locksError !== null ? (
                      <StateNotice
                        kind="error"
                        title="Lock health refresh failed"
                        description={locksError}
                        onRetry={handleRetry}
                      />
                    ) : null}

                    <div className={styles["lockStatsGrid"]}>
                      <div className={styles["lockStatCard"]}>
                        <span className={styles["lockStatLabel"]}>
                          Acquisitions
                        </span>
                        <span className={styles["lockStatValue"]}>
                          {formatInteger(locksHealth.acquisitions)}
                        </span>
                      </div>
                      <div className={styles["lockStatCard"]}>
                        <span className={styles["lockStatLabel"]}>
                          Contention rate
                        </span>
                        <span className={styles["lockStatValue"]}>
                          {formatPercent(locksHealth.contention_rate)}
                        </span>
                      </div>
                      <div className={styles["lockStatCard"]}>
                        <span className={styles["lockStatLabel"]}>
                          Contention events
                        </span>
                        <span className={styles["lockStatValue"]}>
                          {formatInteger(locksHealth.contention_events)}
                        </span>
                      </div>
                      <div className={styles["lockStatCard"]}>
                        <span className={styles["lockStatLabel"]}>
                          Stale locks deleted
                        </span>
                        <span className={styles["lockStatValue"]}>
                          {formatInteger(locksHealth.stale_locks_deleted)}
                        </span>
                      </div>
                      <div className={styles["lockStatCard"]}>
                        <span className={styles["lockStatLabel"]}>
                          Acquire exhausted
                        </span>
                        <span className={styles["lockStatValue"]}>
                          {formatInteger(locksHealth.acquire_exhausted_count)}
                        </span>
                      </div>
                      <div className={styles["lockStatCard"]}>
                        <span className={styles["lockStatLabel"]}>
                          Conflict retries
                        </span>
                        <span className={styles["lockStatValue"]}>
                          {formatInteger(locksHealth.conflict_retries)}
                        </span>
                      </div>
                    </div>

                    <DataTable caption="Backlog lock wait and hold duration distributions">
                      <thead>
                        <tr>
                          <th scope="col">Lock phase</th>
                          <th scope="col" className={dataTableClasses.numeric}>
                            Samples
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
                          <td>Lock wait</td>
                          <td className={dataTableClasses.numeric}>
                            {formatInteger(locksHealth.lock_wait_ms.count)}
                          </td>
                          <td className={dataTableClasses.numeric}>
                            {formatDurationMs(locksHealth.lock_wait_ms.p50_ms)}
                          </td>
                          <td className={dataTableClasses.numeric}>
                            {formatDurationMs(locksHealth.lock_wait_ms.p90_ms)}
                          </td>
                          <td className={dataTableClasses.numeric}>
                            {formatDurationMs(locksHealth.lock_wait_ms.p95_ms)}
                          </td>
                        </tr>
                        <tr>
                          <td>Lock hold</td>
                          <td className={dataTableClasses.numeric}>
                            {formatInteger(locksHealth.lock_hold_ms.count)}
                          </td>
                          <td className={dataTableClasses.numeric}>
                            {formatDurationMs(locksHealth.lock_hold_ms.p50_ms)}
                          </td>
                          <td className={dataTableClasses.numeric}>
                            {formatDurationMs(locksHealth.lock_hold_ms.p90_ms)}
                          </td>
                          <td className={dataTableClasses.numeric}>
                            {formatDurationMs(locksHealth.lock_hold_ms.p95_ms)}
                          </td>
                        </tr>
                      </tbody>
                    </DataTable>
                  </>
                ) : null}
              </div>
            </Panel>
          </div>
        </>
      )}

      <ReviewEffectivenessPanel />
      <CommandBaselinesPanel />
      <CiBaselinesPanel />
    </div>
  );
}
