import { useCallback, useEffect, useState } from "react";
import { useSearchParams } from "react-router";
import { apiClient } from "../../api/client";
import type { components } from "../../api/client";
import { ThroughputBarChart } from "../../charts/ThroughputBarChart";
import {
  DAY_BUCKET_DISABLED_TOOLTIP,
  HOUR_BUCKET_DISABLED_TOOLTIP,
  isThroughputBucketAllowed,
  MAX_THROUGHPUT_BUCKETS,
  resolveThroughputBucketState,
  THROUGHPUT_BUCKET_OPTIONS,
} from "../../charts/throughputGeometry";
import type { ThroughputBucketUnit } from "../../charts/throughputGeometry";
import { Panel, StateNotice } from "../../components";
import { cx } from "../../lib/cx";
import type { FilterState, TimeBounds } from "../../lib/filters";
import { useScopedSnapshot } from "../../lib/useScopedSnapshot";
import { useShell } from "../../shell/ShellContext";
import { buildKpisQuery, buildKpisScopeKey, kpiSnapshot } from "./kpiHelpers";
import { ProductivityPanel } from "./ProductivityPanel";
import styles from "./KpisPage.module.css";

const DAY = 86_400_000;
const units = [
  ...THROUGHPUT_BUCKET_OPTIONS,
  { value: "month", label: "Calendar month" },
] as const;
const views = [
  { value: null, label: "Unsmoothed", days: 0 },
  { value: "7d", label: "Trailing 7 days", days: 7 },
  { value: "30d", label: "Trailing 30 days", days: 30 },
] as const;

function trendSettings(
  filters: FilterState,
  params: URLSearchParams,
  { from, to }: TimeBounds,
) {
  const duration = Date.parse(to) - Date.parse(from);
  const available = duration > 0 && duration <= 90 * DAY;
  const requested = params.get("bucket");
  const raw = resolveThroughputBucketState(filters, requested);
  // Raw throughput includes the end instant; productivity excludes it.
  const activeHour =
    available &&
    Math.ceil(Date.parse(to) / 3_600_000) -
      Math.floor(Date.parse(from) / 3_600_000) <=
      MAX_THROUGHPUT_BUCKETS;
  const bucket: TrendBucket =
    requested === "month" && available
      ? "month"
      : requested === "hour" && activeHour
        ? "hour"
        : raw.effectiveBucket;
  const rawBucket = bucket === "month" ? "week" : raw.effectiveBucket;
  const rolling =
    views.find(
      (view) =>
        view.value === params.get("rolling") &&
        available &&
        duration >= view.days * DAY,
    )?.value ?? null;
  return {
    bucket,
    rawBucket,
    rolling,
    duration,
    available,
    defaultBucket: raw.defaultBucket,
    disabled: {
      hour:
        raw.hourDisabled && !activeHour ? HOUR_BUCKET_DISABLED_TOOLTIP : null,
      day: raw.dayDisabled ? DAY_BUCKET_DISABLED_TOOLTIP : null,
      week: isThroughputBucketAllowed(filters, "week")
        ? null
        : "Week view supports up to 366 buckets",
      month: available
        ? null
        : "Calendar months require a nonempty window of at most 90 days",
    },
  };
}

export function ThroughputPanel() {
  const { filters, searchParams, getTimeBounds } = useShell();
  const [, setSearchParams] = useSearchParams();
  const scopeKey = buildKpisScopeKey(filters);
  const bounds = getTimeBounds();
  const settings = trendSettings(filters, searchParams, bounds);
  const { bucket, defaultBucket, rolling, disabled, available, duration } =
    settings;
  const urlBucket = bucket === defaultBucket ? null : bucket;
  const update = useCallback(
    (unit: string | null, view: string | null, replace = false) => {
      setSearchParams(
        (prev) => {
          const next = new URLSearchParams(prev);
          if (unit) next.set("bucket", unit);
          else next.delete("bucket");
          if (view) next.set("rolling", view);
          else next.delete("rolling");
          return next;
        },
        { replace },
      );
    },
    [setSearchParams],
  );
  useEffect(() => {
    if (
      urlBucket !== searchParams.get("bucket") ||
      rolling !== searchParams.get("rolling")
    ) {
      update(urlBucket, rolling, true);
    }
  }, [searchParams, urlBucket, rolling, update]);

  return (
    <>
      <div className={styles["bandHeader"]}>
        <span>UTC buckets</span>
        <fieldset
          className={styles["unitSelector"]}
          aria-label="Throughput time unit"
        >
          {units.map(({ value, label }) => (
            <button
              type="button"
              key={value}
              className={cx(
                styles["unitButton"],
                bucket === value && styles["unitButtonActive"],
              )}
              aria-pressed={bucket === value && !disabled[value]}
              disabled={!!disabled[value]}
              title={disabled[value] ?? undefined}
              onClick={() =>
                update(value === defaultBucket ? null : value, rolling)
              }
            >
              {label}
            </button>
          ))}
        </fieldset>
        <fieldset
          className={styles["unitSelector"]}
          aria-label="Scorecard trend"
        >
          {views.map(({ value, label, days }) => (
            <button
              type="button"
              key={label}
              className={cx(
                styles["unitButton"],
                rolling === value && styles["unitButtonActive"],
              )}
              aria-pressed={rolling === value}
              disabled={!available || duration < days * DAY}
              onClick={() => update(urlBucket, value)}
            >
              {label}
            </button>
          ))}
        </fieldset>
      </div>
      <p className={styles["scopeNote"]}>
        Up to 366 UTC buckets. Weeks start Monday. Trailing views need a full
        lookback inside the window and apply only to scorecard trends. Raw
        delivery stays unsmoothed.
        {bucket === "month" &&
          " Raw delivery uses weeks because it does not support calendar months."}
        {bucket === "hour" &&
          settings.rawBucket === "day" &&
          " Raw delivery uses days because counting the end instant would exceed 366 hours."}
        {searchParams.has("model") &&
          " Model filter not applied: both throughput measures cover all models. Mixed execution has no unique model-hour."}
      </p>
      <TrendPanels key={scopeKey} initialBounds={bounds} {...settings} />
    </>
  );
}

export type TrendScope = TimeBounds & { repo?: string; agent?: string };
export type TrendBucket = components["schemas"]["ActiveBucketUnit"];

function TrendPanels({
  initialBounds,
  bucket,
  rawBucket,
  rolling,
  available,
  disabled,
}: ReturnType<typeof trendSettings> & { initialBounds: TimeBounds }) {
  const { filters, getTimeBounds, subscribeToRefresh } = useShell();
  // Pin both trends to the same window until the next shell refresh.
  const [scope, setScope] = useState(() =>
    buildKpisQuery(filters, initialBounds),
  );
  useEffect(
    () =>
      subscribeToRefresh((reason) => {
        if (reason !== "initial" && reason !== "scope_change")
          setScope(buildKpisQuery(filters, getTimeBounds()));
      }),
    [filters, getTimeBounds, subscribeToRefresh],
  );
  return (
    <>
      {available ? (
        <ProductivityPanel scope={scope} bucket={bucket} rolling={rolling} />
      ) : (
        <StateNotice
          kind="empty"
          title="Productivity unavailable"
          description="Choose a nonempty window of at most 90 days for productivity and calendar months."
        />
      )}
      {disabled[rawBucket] ? (
        <StateNotice
          kind="empty"
          title="Delivery throughput unavailable"
          description="Narrow the range to at most 366 UTC weeks."
        />
      ) : (
        <RawThroughput scope={scope} bucket={rawBucket} />
      )}
    </>
  );
}

function RawThroughput({
  scope,
  bucket,
}: {
  scope: TrendScope;
  bucket: ThroughputBucketUnit;
}) {
  const {
    data,
    errorMessage: error,
    refresh,
  } = useScopedSnapshot({
    scopeKey: bucket,
    refreshKey: scope,
    networkErrorMessage: "Unable to reach telemetry",
    load: async () => {
      const result = await apiClient.GET("/v1/kpis/throughput", {
        params: { query: { ...scope, bucket } },
      });
      return kpiSnapshot(result);
    },
  });
  return (
    <Panel
      title="Delivery Throughput"
      subtitle={`Merged pull requests per elapsed ${bucket}, split into autonomous and human-merged deliveries`}
    >
      <div className={styles["sectionStack"]}>
        {error && (
          <StateNotice
            kind="error"
            title={
              data
                ? "Delivery throughput refresh failed"
                : "Unable to load delivery throughput"
            }
            description={error}
            onRetry={() => void refresh()}
          />
        )}
        {data ? (
          <ThroughputBarChart series={data} />
        ) : (
          !error && (
            <StateNotice kind="loading" title="Loading delivery throughput" />
          )
        )}
      </div>
    </Panel>
  );
}
