import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { useSearchParams } from "react-router";
import { apiClient } from "../../api/client";
import { ThroughputBarChart } from "../../charts/ThroughputBarChart";
import {
  DAY_BUCKET_DISABLED_TOOLTIP,
  HOUR_BUCKET_DISABLED_TOOLTIP,
  resolveThroughputBucketState,
  THROUGHPUT_BUCKET_OPTIONS,
} from "../../charts/throughputGeometry";
import type {
  ThroughputBucketUnit,
  ThroughputSeriesResponse,
} from "../../charts/throughputGeometry";
import { Panel, StateNotice } from "../../components";
import { cx } from "../../lib/cx";
import { useShell } from "../../shell/ShellContext";
import { buildThroughputScopeKey } from "./kpiHelpers";
import styles from "./KpisPage.module.css";

interface ThroughputPanelState {
  readonly key: string;
  readonly series: ThroughputSeriesResponse | null;
  readonly error: string | null;
}

async function fetchThroughputSeries(
  repo: string | null,
  agent: string | null,
  from: string,
  to: string,
  bucket: ThroughputBucketUnit,
): Promise<{
  readonly data: ThroughputSeriesResponse | null;
  readonly notFound: boolean;
  readonly error: string | null;
}> {
  const query: {
    repo?: string;
    agent?: string;
    from?: string;
    to?: string;
    bucket?: ThroughputBucketUnit;
  } = {
    from,
    to,
    bucket,
  };
  if (repo !== null) {
    query.repo = repo;
  }
  if (agent !== null) {
    query.agent = agent;
  }

  try {
    const result = await apiClient.GET("/v1/kpis/throughput", {
      params: { query },
    });
    if (result.data !== undefined) {
      return { data: result.data, notFound: false, error: null };
    }
    return {
      data: null,
      notFound: result.response.status === 404,
      error: `Unable to load delivery throughput (HTTP ${result.response.status})`,
    };
  } catch {
    return {
      data: null,
      notFound: false,
      error: "Unable to reach /v1/kpis/throughput telemetry endpoint",
    };
  }
}

export function ThroughputPanel() {
  const { filters, getTimeBounds, subscribeToRefresh } = useShell();
  const [searchParams, setSearchParams] = useSearchParams();

  const rawBucketParam = searchParams.get("bucket");
  const bucketState = useMemo(
    () => resolveThroughputBucketState(filters, rawBucketParam),
    [filters, rawBucketParam],
  );

  // Clean up redundant (equals default) or invalid/disallowed `?bucket=` params.
  useEffect(() => {
    if (!bucketState.needsUrlClear) {
      return;
    }
    setSearchParams(
      (prev) => {
        if (!prev.has("bucket")) {
          return prev;
        }
        const next = new URLSearchParams(prev);
        next.delete("bucket");
        return next;
      },
      { replace: true },
    );
  }, [bucketState.needsUrlClear, setSearchParams]);

  const currentScopeKey = useMemo(
    () => buildThroughputScopeKey(filters, bucketState.effectiveBucket),
    [filters, bucketState.effectiveBucket],
  );

  const [panelState, setPanelState] = useState<ThroughputPanelState | null>(
    null,
  );

  const isCurrentScope = panelState?.key === currentScopeKey;
  const activeSeries = isCurrentScope ? panelState.series : null;
  const activeError = isCurrentScope ? panelState.error : null;
  const isLoading = !isCurrentScope;

  const activeRef = useRef<boolean>(true);
  const requestSeqRef = useRef<number>(0);

  const loadThroughput = useCallback((): Promise<void> => {
    const requestSeq = requestSeqRef.current + 1;
    requestSeqRef.current = requestSeq;
    const targetKey = currentScopeKey;
    const { from, to } = getTimeBounds();

    return fetchThroughputSeries(
      filters.repo,
      filters.agent,
      from,
      to,
      bucketState.effectiveBucket,
    ).then((result) => {
      if (!activeRef.current || requestSeqRef.current !== requestSeq) {
        return;
      }
      setPanelState((prev) => {
        if (result.data !== null) {
          return {
            key: targetKey,
            series: result.data,
            error: null,
          };
        }
        const retainPrevious =
          !result.notFound && prev !== null && prev.key === targetKey;
        return {
          key: targetKey,
          series: retainPrevious ? prev.series : null,
          error: result.error,
        };
      });
    });
  }, [
    currentScopeKey,
    filters.repo,
    filters.agent,
    getTimeBounds,
    bucketState.effectiveBucket,
  ]);

  useEffect(() => {
    activeRef.current = true;
    void loadThroughput();
    return () => {
      activeRef.current = false;
      requestSeqRef.current += 1;
    };
  }, [loadThroughput]);

  useEffect(() => {
    return subscribeToRefresh((reason) => {
      if (reason === "initial" || reason === "scope_change") {
        return;
      }
      void loadThroughput();
    });
  }, [subscribeToRefresh, loadThroughput]);

  const handleSelectBucket = useCallback(
    (nextUnit: ThroughputBucketUnit) => {
      setSearchParams(
        (prev) => {
          const next = new URLSearchParams(prev);
          if (nextUnit === bucketState.defaultBucket) {
            next.delete("bucket");
          } else {
            next.set("bucket", nextUnit);
          }
          return next;
        },
        { replace: false },
      );
    },
    [bucketState.defaultBucket, setSearchParams],
  );

  const handleRetry = useCallback(() => {
    setPanelState((prev) =>
      prev !== null && prev.key === currentScopeKey && prev.series !== null
        ? { ...prev, error: null }
        : null,
    );
    void loadThroughput();
  }, [currentScopeKey, loadThroughput]);

  return (
    <Panel
      title="Delivery Throughput"
      subtitle="UTC time-bucketed merged pull requests split into autonomous and human-merged deliveries"
      actions={
        <fieldset
          className={styles["unitSelector"]}
          aria-label="Throughput time unit"
        >
          {THROUGHPUT_BUCKET_OPTIONS.map((option) => {
            const isSelected = bucketState.effectiveBucket === option.value;
            const isDisabled =
              (option.value === "hour" && bucketState.hourDisabled) ||
              (option.value === "day" && bucketState.dayDisabled);
            const disabledTooltip =
              option.value === "hour" && bucketState.hourDisabled
                ? HOUR_BUCKET_DISABLED_TOOLTIP
                : option.value === "day" && bucketState.dayDisabled
                  ? DAY_BUCKET_DISABLED_TOOLTIP
                  : undefined;

            return (
              <button
                key={option.value}
                type="button"
                className={cx(
                  styles["unitButton"],
                  isSelected && styles["unitButtonActive"],
                )}
                aria-pressed={isSelected}
                disabled={isDisabled}
                title={disabledTooltip}
                onClick={() => handleSelectBucket(option.value)}
              >
                {option.label}
              </button>
            );
          })}
        </fieldset>
      }
    >
      {isLoading ? (
        <StateNotice
          kind="loading"
          title="Loading delivery throughput"
          description="Fetching UTC bucketed merge throughput from /v1/kpis/throughput."
        />
      ) : activeSeries === null && activeError !== null ? (
        <StateNotice
          kind="error"
          title="Unable to load delivery throughput"
          description={activeError}
          onRetry={handleRetry}
        />
      ) : activeSeries !== null ? (
        <div className={styles["sectionStack"]}>
          {activeError !== null ? (
            <StateNotice
              kind="error"
              title="Delivery throughput refresh failed"
              description={activeError}
              onRetry={handleRetry}
            />
          ) : null}
          <ThroughputBarChart series={activeSeries} />
        </div>
      ) : null}
    </Panel>
  );
}
