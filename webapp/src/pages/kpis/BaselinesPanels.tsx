import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { apiClient } from "../../api/client";
import { TrendSparkline } from "../../charts/TrendSparkline";
import {
  DataTable,
  dataTableClasses,
  Panel,
  RepoBadge,
  StateNotice,
} from "../../components";
import { formatDurationMs } from "../../lib/format";
import { useShell } from "../../shell/ShellContext";
import {
  buildKpisScopeKey,
  formatBranchContextBadge,
  formatInteger,
  formatP50Delta,
  hasPostMergeCiBaselines,
  pairCiBaselines,
  toCiSparklineSamples,
} from "./kpiHelpers";
import type { CiBaselinesResponse, DurationDistribution } from "./kpiHelpers";
import styles from "./BaselinesPanels.module.css";

interface CiBaselinesState {
  readonly key: string;
  readonly response: CiBaselinesResponse | null;
  readonly error: string | null;
}

async function fetchCiBaselines(
  repo: string | null,
  agent: string | null,
  from: string,
  to: string,
): Promise<{
  readonly data: CiBaselinesResponse | null;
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
    const result = await apiClient.GET("/v1/baselines/ci", {
      params: { query },
    });
    if (result.data !== undefined) {
      return { data: result.data, notFound: false, error: null };
    }
    return {
      data: null,
      notFound: result.response.status === 404,
      error: `Unable to load CI baselines (HTTP ${result.response.status})`,
    };
  } catch {
    return {
      data: null,
      notFound: false,
      error: "Unable to reach /v1/baselines/ci telemetry endpoint",
    };
  }
}

function BaselineLegend() {
  return (
    <ul className={styles["legend"]} aria-label="Branch context legend">
      <li className={styles["legendItem"]}>
        <span
          className={`${styles["swatch"]} ${styles["swatchPr"]}`}
          aria-hidden="true"
        />
        <span>Pre-merge (PR)</span>
      </li>
      <li className={styles["legendItem"]}>
        <span
          className={`${styles["swatch"]} ${styles["swatchMain"]}`}
          aria-hidden="true"
        />
        <span>Post-merge (main)</span>
      </li>
    </ul>
  );
}

function DistributionCell({
  distribution,
}: {
  readonly distribution: DurationDistribution | null;
}) {
  if (distribution === null) {
    return <span className={styles["deltaNeutral"]}>—</span>;
  }
  return (
    <span className={styles["cellStack"]}>
      <span className={styles["cellPrimary"]}>
        {`${formatDurationMs(distribution.p50_ms)} / ${formatDurationMs(distribution.p90_ms)}`}
      </span>
      <span className={styles["cellSecondary"]}>
        {`n=${formatInteger(distribution.count)}`}
      </span>
    </span>
  );
}

function DeltaCell({
  preP50Ms,
  postP50Ms,
}: {
  readonly preP50Ms: number | null | undefined;
  readonly postP50Ms: number | null | undefined;
}) {
  const delta = formatP50Delta(preP50Ms, postP50Ms);
  const className =
    delta.direction === "faster"
      ? styles["deltaFaster"]
      : delta.direction === "slower"
        ? styles["deltaSlower"]
        : styles["deltaNeutral"];
  return <span className={className}>{delta.label}</span>;
}

export function CiBaselinesPanel() {
  const { filters, getTimeBounds, subscribeToRefresh } = useShell();

  const currentScopeKey = useMemo(() => buildKpisScopeKey(filters), [filters]);

  const [panelState, setPanelState] = useState<CiBaselinesState | null>(null);

  const isCurrentScope = panelState?.key === currentScopeKey;
  const activeResponse = isCurrentScope ? panelState.response : null;
  const activeError = isCurrentScope ? panelState.error : null;
  const isLoading = !isCurrentScope;

  const activeRef = useRef<boolean>(true);
  const requestSeqRef = useRef<number>(0);

  const loadData = useCallback((): Promise<void> => {
    const requestSeq = requestSeqRef.current + 1;
    requestSeqRef.current = requestSeq;
    const targetKey = currentScopeKey;
    const { from, to } = getTimeBounds();

    return fetchCiBaselines(filters.repo, filters.agent, from, to).then(
      (result) => {
        if (!activeRef.current || requestSeqRef.current !== requestSeq) {
          return;
        }
        setPanelState((prev) => {
          if (result.data !== null) {
            return {
              key: targetKey,
              response: result.data,
              error: null,
            };
          }
          const retainPrevious =
            !result.notFound && prev !== null && prev.key === targetKey;
          return {
            key: targetKey,
            response: retainPrevious ? prev.response : null,
            error: result.error,
          };
        });
      },
    );
  }, [currentScopeKey, filters.repo, filters.agent, getTimeBounds]);

  useEffect(() => {
    activeRef.current = true;
    void loadData();
    return () => {
      activeRef.current = false;
      requestSeqRef.current += 1;
    };
  }, [loadData]);

  useEffect(() => {
    return subscribeToRefresh((reason) => {
      if (reason === "initial" || reason === "scope_change") {
        return;
      }
      void loadData();
    });
  }, [subscribeToRefresh, loadData]);

  const handleRetry = useCallback(() => {
    setPanelState((prev) =>
      prev !== null && prev.key === currentScopeKey && prev.response !== null
        ? { ...prev, error: null }
        : null,
    );
    void loadData();
  }, [currentScopeKey, loadData]);

  const hasPostMergeData = useMemo(
    () =>
      activeResponse !== null && hasPostMergeCiBaselines(activeResponse.groups),
    [activeResponse],
  );

  const pairedRows = useMemo(
    () =>
      activeResponse !== null ? pairCiBaselines(activeResponse.groups) : [],
    [activeResponse],
  );

  const showRepoColumn = filters.repo === null;

  return (
    <Panel
      title="Rolling CI Baselines"
      subtitle={
        hasPostMergeData
          ? "Pre-merge (PR) vs. post-merge (main) CI check durations grouped by (repo, check_name, runner_label)"
          : "Rolling CI check durations grouped by (repo, check_name, runner_label)"
      }
      {...(hasPostMergeData ? { actions: <BaselineLegend /> } : {})}
      flush
    >
      {isLoading ? (
        <div className={styles["noticePad"]}>
          <StateNotice
            kind="loading"
            title="Loading CI baselines"
            description="Fetching rolling CI check baselines from /v1/baselines/ci."
          />
        </div>
      ) : activeError !== null && activeResponse === null ? (
        <div className={styles["noticePad"]}>
          <StateNotice
            kind="error"
            title="Unable to load CI baselines"
            description={activeError}
            onRetry={handleRetry}
          />
        </div>
      ) : (
        <>
          {activeError !== null ? (
            <div className={styles["noticePad"]}>
              <StateNotice
                kind="error"
                title="CI baselines refresh failed"
                description={activeError}
                onRetry={handleRetry}
              />
            </div>
          ) : null}

          {pairedRows.length === 0 ? (
            <div className={styles["noticePad"]}>
              <StateNotice
                kind="empty"
                title="No CI baselines recorded"
                description="No rolling CI check duration samples exist for this repository, agent, and time window."
              />
            </div>
          ) : hasPostMergeData ? (
            <DataTable caption="Rolling CI check baselines comparing pre-merge PR and post-merge main durations">
              <thead>
                <tr>
                  {showRepoColumn ? <th scope="col">Repository</th> : null}
                  <th scope="col">CI check</th>
                  <th scope="col">Runner</th>
                  <th scope="col" className={dataTableClasses.numeric}>
                    Pre-merge PR (p50 / p90)
                  </th>
                  <th scope="col" className={dataTableClasses.numeric}>
                    Post-merge main (p50 / p90)
                  </th>
                  <th scope="col" className={dataTableClasses.numeric}>
                    p50 delta
                  </th>
                  <th scope="col">Recent trend</th>
                </tr>
              </thead>
              <tbody>
                {pairedRows.map((row) => {
                  const otherContextLabel =
                    row.otherContext !== null
                      ? formatBranchContextBadge(
                          row.otherContext.branch_context,
                        )
                      : null;

                  return (
                    <tr key={row.key}>
                      {showRepoColumn ? (
                        <td>
                          <RepoBadge repo={row.repo} />
                        </td>
                      ) : null}
                      <td>
                        <span className={styles["checkCell"]}>
                          <span className={styles["modelPrimary"]}>
                            {row.check_name}
                          </span>
                          {otherContextLabel !== null ? (
                            <span className={styles["contextBadge"]}>
                              {otherContextLabel}
                            </span>
                          ) : null}
                        </span>
                      </td>
                      <td>
                        <span className={styles["codeBadge"]}>
                          {row.runner_label}
                        </span>
                      </td>
                      {row.otherContext !== null ? (
                        <>
                          <td colSpan={2} className={dataTableClasses.numeric}>
                            <DistributionCell
                              distribution={row.otherContext.distribution}
                            />
                          </td>
                          <td className={dataTableClasses.numeric}>
                            <span className={styles["deltaNeutral"]}>—</span>
                          </td>
                        </>
                      ) : (
                        <>
                          <td className={dataTableClasses.numeric}>
                            <DistributionCell
                              distribution={row.preMerge?.distribution ?? null}
                            />
                          </td>
                          <td className={dataTableClasses.numeric}>
                            <DistributionCell
                              distribution={row.postMerge?.distribution ?? null}
                            />
                          </td>
                          <td className={dataTableClasses.numeric}>
                            <DeltaCell
                              preP50Ms={row.preMerge?.distribution.p50_ms}
                              postP50Ms={row.postMerge?.distribution.p50_ms}
                            />
                          </td>
                        </>
                      )}
                      <td>
                        <div className={styles["sparklineStack"]}>
                          {row.otherContext !== null &&
                          otherContextLabel !== null ? (
                            <TrendSparkline
                              samples={toCiSparklineSamples(
                                row.otherContext.recent_samples,
                              )}
                              label={`${row.check_name} (${row.runner_label}) ${otherContextLabel} trend`}
                              tone="neutral"
                              seriesLabel={otherContextLabel}
                            />
                          ) : (
                            <>
                              {row.preMerge !== null ? (
                                <TrendSparkline
                                  samples={toCiSparklineSamples(
                                    row.preMerge.recent_samples,
                                  )}
                                  label={`${row.check_name} (${row.runner_label}) pre-merge PR trend`}
                                  tone="pr"
                                  seriesLabel="PR"
                                />
                              ) : null}
                              {row.postMerge !== null ? (
                                <TrendSparkline
                                  samples={toCiSparklineSamples(
                                    row.postMerge.recent_samples,
                                  )}
                                  label={`${row.check_name} (${row.runner_label}) post-merge main trend`}
                                  tone="main"
                                  seriesLabel="main"
                                />
                              ) : null}
                            </>
                          )}
                        </div>
                      </td>
                    </tr>
                  );
                })}
              </tbody>
            </DataTable>
          ) : (
            <DataTable caption="Rolling CI check baselines">
              <thead>
                <tr>
                  {showRepoColumn ? <th scope="col">Repository</th> : null}
                  <th scope="col">CI check</th>
                  <th scope="col">Runner</th>
                  <th scope="col" className={dataTableClasses.numeric}>
                    Duration (p50 / p90)
                  </th>
                  <th scope="col" className={dataTableClasses.numeric}>
                    Samples (n)
                  </th>
                  <th scope="col">Recent trend</th>
                </tr>
              </thead>
              <tbody>
                {pairedRows.map((row) => {
                  const singleGroup = row.otherContext ?? row.preMerge;
                  const otherContextLabel =
                    row.otherContext !== null
                      ? formatBranchContextBadge(
                          row.otherContext.branch_context,
                        )
                      : null;

                  return (
                    <tr key={row.key}>
                      {showRepoColumn ? (
                        <td>
                          <RepoBadge repo={row.repo} />
                        </td>
                      ) : null}
                      <td>
                        <span className={styles["checkCell"]}>
                          <span className={styles["modelPrimary"]}>
                            {row.check_name}
                          </span>
                          {otherContextLabel !== null ? (
                            <span className={styles["contextBadge"]}>
                              {otherContextLabel}
                            </span>
                          ) : null}
                        </span>
                      </td>
                      <td>
                        <span className={styles["codeBadge"]}>
                          {row.runner_label}
                        </span>
                      </td>
                      <td className={dataTableClasses.numeric}>
                        {singleGroup !== null ? (
                          <span className={styles["cellPrimary"]}>
                            {`${formatDurationMs(singleGroup.distribution.p50_ms)} / ${formatDurationMs(singleGroup.distribution.p90_ms)}`}
                          </span>
                        ) : (
                          <span className={styles["deltaNeutral"]}>—</span>
                        )}
                      </td>
                      <td className={dataTableClasses.numeric}>
                        {singleGroup !== null ? (
                          <span className={styles["cellPrimary"]}>
                            {formatInteger(singleGroup.distribution.count)}
                          </span>
                        ) : (
                          <span className={styles["deltaNeutral"]}>—</span>
                        )}
                      </td>
                      <td>
                        <div className={styles["sparklineStack"]}>
                          {row.otherContext !== null &&
                          otherContextLabel !== null ? (
                            <TrendSparkline
                              samples={toCiSparklineSamples(
                                row.otherContext.recent_samples,
                              )}
                              label={`${row.check_name} (${row.runner_label}) ${otherContextLabel} trend`}
                              tone="neutral"
                              seriesLabel={otherContextLabel}
                            />
                          ) : row.preMerge !== null ? (
                            <TrendSparkline
                              samples={toCiSparklineSamples(
                                row.preMerge.recent_samples,
                              )}
                              label={`${row.check_name} (${row.runner_label}) pre-merge PR trend`}
                              tone="pr"
                            />
                          ) : null}
                        </div>
                      </td>
                    </tr>
                  );
                })}
              </tbody>
            </DataTable>
          )}
        </>
      )}
    </Panel>
  );
}
