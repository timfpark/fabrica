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
  formatInteger,
  formatP50Delta,
  pairCiBaselines,
  pairCommandBaselines,
  toCiSparklineSamples,
  toCommandSparklineSamples,
} from "./kpiHelpers";
import type {
  CiBaselinesResponse,
  CommandBaselinesResponse,
  DurationDistribution,
} from "./kpiHelpers";
import styles from "./BaselinesPanels.module.css";

async function fetchCommandBaselines(
  repo: string | null,
  agent: string | null,
  from: string,
  to: string,
): Promise<{
  readonly data: CommandBaselinesResponse | null;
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
    const result = await apiClient.GET("/v1/baselines/commands", {
      params: { query },
    });
    if (result.data !== undefined) {
      return { data: result.data, error: null };
    }
    return {
      data: null,
      error: `Unable to load command baselines (HTTP ${result.response.status})`,
    };
  } catch {
    return {
      data: null,
      error: "Unable to reach /v1/baselines/commands telemetry endpoint",
    };
  }
}

async function fetchCiBaselines(
  repo: string | null,
  agent: string | null,
  from: string,
  to: string,
): Promise<{
  readonly data: CiBaselinesResponse | null;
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
      return { data: result.data, error: null };
    }
    return {
      data: null,
      error: `Unable to load CI baselines (HTTP ${result.response.status})`,
    };
  } catch {
    return {
      data: null,
      error: "Unable to reach /v1/baselines/ci telemetry endpoint",
    };
  }
}

function BaselineLegend() {
  return (
    <div className={styles["legend"]} aria-label="Branch context legend">
      <span className={styles["legendItem"]}>
        <span
          className={`${styles["swatch"]} ${styles["swatchPr"]}`}
          aria-hidden="true"
        />
        <span>Pre-merge (PR)</span>
      </span>
      <span className={styles["legendItem"]}>
        <span
          className={`${styles["swatch"]} ${styles["swatchMain"]}`}
          aria-hidden="true"
        />
        <span>Post-merge (main)</span>
      </span>
    </div>
  );
}

function CommandHostCell({
  commandFingerprint,
  hostProfileHash,
}: {
  readonly commandFingerprint: string;
  readonly hostProfileHash: string;
}) {
  return (
    <span className={styles["modelCell"]}>
      <span className={styles["modelPrimary"]}>{commandFingerprint}</span>
      <span className={styles["modelSecondary"]}>{hostProfileHash}</span>
    </span>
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

export function CommandBaselinesPanel() {
  const { filters, getTimeBounds, subscribeToRefresh } = useShell();

  const [response, setResponse] = useState<CommandBaselinesResponse | null>(
    null,
  );
  const [error, setError] = useState<string | null>(null);
  const [isLoading, setIsLoading] = useState<boolean>(true);

  const activeRef = useRef<boolean>(true);
  const requestSeqRef = useRef<number>(0);

  const loadData = useCallback((): Promise<void> => {
    const requestSeq = requestSeqRef.current + 1;
    requestSeqRef.current = requestSeq;
    const { from, to } = getTimeBounds();

    return fetchCommandBaselines(filters.repo, filters.agent, from, to).then(
      (result) => {
        if (!activeRef.current || requestSeqRef.current !== requestSeq) {
          return;
        }
        if (result.data !== null) {
          setResponse(result.data);
        }
        setError(result.error);
        setIsLoading(false);
      },
    );
  }, [filters.repo, filters.agent, getTimeBounds]);

  useEffect(() => {
    activeRef.current = true;
    void loadData();
    return () => {
      activeRef.current = false;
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
    setIsLoading(true);
    void loadData();
  }, [loadData]);

  const pairedRows = useMemo(
    () => (response !== null ? pairCommandBaselines(response.groups) : []),
    [response],
  );

  const showRepoColumn = filters.repo === null;

  return (
    <Panel
      title="Rolling Command Baselines"
      subtitle="Pre-merge (PR) vs. post-merge (main) command durations grouped by (repo, command_fingerprint, cache_state, host_profile_hash)"
      actions={<BaselineLegend />}
      flush
    >
      {isLoading && response === null ? (
        <div className={styles["noticePad"]}>
          <StateNotice
            kind="loading"
            title="Loading command baselines"
            description="Fetching rolling command execution baselines from /v1/baselines/commands."
          />
        </div>
      ) : error !== null && response === null ? (
        <div className={styles["noticePad"]}>
          <StateNotice
            kind="error"
            title="Unable to load command baselines"
            description={error}
            onRetry={handleRetry}
          />
        </div>
      ) : (
        <>
          {error !== null ? (
            <div className={styles["noticePad"]}>
              <StateNotice
                kind="error"
                title="Command baselines refresh failed"
                description={error}
                onRetry={handleRetry}
              />
            </div>
          ) : null}

          {pairedRows.length === 0 ? (
            <div className={styles["noticePad"]}>
              <StateNotice
                kind="empty"
                title="No command baselines recorded"
                description="No rolling command duration samples exist for this repository, agent, and time window."
              />
            </div>
          ) : (
            <DataTable caption="Rolling command execution baselines comparing pre-merge PR and post-merge main durations">
              <thead>
                <tr>
                  {showRepoColumn ? <th scope="col">Repository</th> : null}
                  <th scope="col">Command / Host profile</th>
                  <th scope="col">Cache</th>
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
                {pairedRows.map((row) => (
                  <tr key={row.key}>
                    {showRepoColumn ? (
                      <td>
                        <RepoBadge repo={row.repo} />
                      </td>
                    ) : null}
                    <td>
                      <CommandHostCell
                        commandFingerprint={row.command_fingerprint}
                        hostProfileHash={row.host_profile_hash}
                      />
                    </td>
                    <td>
                      <span className={styles["codeBadge"]}>
                        {row.cache_state}
                      </span>
                    </td>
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
                    <td>
                      <div className={styles["sparklineStack"]}>
                        {row.preMerge !== null ? (
                          <TrendSparkline
                            samples={toCommandSparklineSamples(
                              row.preMerge.recent_samples,
                            )}
                            label={`${row.command_fingerprint} (${row.cache_state}, ${row.host_profile_hash}) pre-merge PR trend`}
                            tone="pr"
                            seriesLabel="PR"
                          />
                        ) : null}
                        {row.postMerge !== null ? (
                          <TrendSparkline
                            samples={toCommandSparklineSamples(
                              row.postMerge.recent_samples,
                            )}
                            label={`${row.command_fingerprint} (${row.cache_state}, ${row.host_profile_hash}) post-merge main trend`}
                            tone="main"
                            seriesLabel="main"
                          />
                        ) : null}
                      </div>
                    </td>
                  </tr>
                ))}
              </tbody>
            </DataTable>
          )}
        </>
      )}
    </Panel>
  );
}

export function CiBaselinesPanel() {
  const { filters, getTimeBounds, subscribeToRefresh } = useShell();

  const [response, setResponse] = useState<CiBaselinesResponse | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [isLoading, setIsLoading] = useState<boolean>(true);

  const activeRef = useRef<boolean>(true);
  const requestSeqRef = useRef<number>(0);

  const loadData = useCallback((): Promise<void> => {
    const requestSeq = requestSeqRef.current + 1;
    requestSeqRef.current = requestSeq;
    const { from, to } = getTimeBounds();

    return fetchCiBaselines(filters.repo, filters.agent, from, to).then(
      (result) => {
        if (!activeRef.current || requestSeqRef.current !== requestSeq) {
          return;
        }
        if (result.data !== null) {
          setResponse(result.data);
        }
        setError(result.error);
        setIsLoading(false);
      },
    );
  }, [filters.repo, filters.agent, getTimeBounds]);

  useEffect(() => {
    activeRef.current = true;
    void loadData();
    return () => {
      activeRef.current = false;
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
    setIsLoading(true);
    void loadData();
  }, [loadData]);

  const pairedRows = useMemo(
    () => (response !== null ? pairCiBaselines(response.groups) : []),
    [response],
  );

  const showRepoColumn = filters.repo === null;

  return (
    <Panel
      title="Rolling CI Baselines"
      subtitle="Pre-merge (PR) vs. post-merge (main) CI check durations grouped by (repo, check_name, runner_label)"
      actions={<BaselineLegend />}
      flush
    >
      {isLoading && response === null ? (
        <div className={styles["noticePad"]}>
          <StateNotice
            kind="loading"
            title="Loading CI baselines"
            description="Fetching rolling CI check baselines from /v1/baselines/ci."
          />
        </div>
      ) : error !== null && response === null ? (
        <div className={styles["noticePad"]}>
          <StateNotice
            kind="error"
            title="Unable to load CI baselines"
            description={error}
            onRetry={handleRetry}
          />
        </div>
      ) : (
        <>
          {error !== null ? (
            <div className={styles["noticePad"]}>
              <StateNotice
                kind="error"
                title="CI baselines refresh failed"
                description={error}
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
          ) : (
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
                {pairedRows.map((row) => (
                  <tr key={row.key}>
                    {showRepoColumn ? (
                      <td>
                        <RepoBadge repo={row.repo} />
                      </td>
                    ) : null}
                    <td>
                      <span className={styles["modelPrimary"]}>
                        {row.check_name}
                      </span>
                    </td>
                    <td>
                      <span className={styles["codeBadge"]}>
                        {row.runner_label}
                      </span>
                    </td>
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
                    <td>
                      <div className={styles["sparklineStack"]}>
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
                      </div>
                    </td>
                  </tr>
                ))}
              </tbody>
            </DataTable>
          )}
        </>
      )}
    </Panel>
  );
}
