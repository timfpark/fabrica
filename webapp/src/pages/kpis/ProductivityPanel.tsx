import { useMemo, useState } from "react";
import { apiClient } from "../../api/client";
import type { components } from "../../api/client";
import { ScorecardTrend } from "../../charts/ScorecardTrend";
import { formatBucketTickUtc } from "../../charts/throughputGeometry";
import chart from "../../charts/ThroughputBarChart.module.css";
import {
  DataTable,
  dataTableClasses,
  Panel,
  StateNotice,
} from "../../components";
import { formatCompactUtc, formatPercent } from "../../lib/format";
import { useScopedSnapshot } from "../../lib/useScopedSnapshot";
import { kpiSnapshot } from "./kpiHelpers";
import { ProductivityContributors } from "./ProductivityContributors";
import type { ContributorScope } from "./ProductivityContributors";
import type { TrendBucket, TrendScope } from "./ThroughputPanel";
import styles from "./KpisPage.module.css";

type Sample = components["schemas"]["ActiveThroughputSample"];
type Series = components["schemas"]["ActiveThroughputSeries"];

function decimal(value: number) {
  return value > 0 && value < 0.01 ? "<0.01" : value.toFixed(2);
}

function period(sample: Sample) {
  return `${formatCompactUtc(sample.from)} – ${formatCompactUtc(sample.to)}`;
}

function count(n: number, label: string) {
  return `${n} ${label}${n === 1 ? "" : "s"}`;
}

function measurements(sample: Sample) {
  const known = sample.autonomous_merged_prs + sample.human_merged_prs;
  const total = known + sample.unknown_merger;
  const sparse = known < 10;
  const value =
    sample.active_agent_hours > 0 &&
    !sample.missing_intervals &&
    !sample.untracked_merges
      ? (sample.prs_per_active_agent_hour ?? null)
      : null;
  return {
    value,
    sparse,
    rate: value === null ? "Unavailable" : decimal(value),
    numerator: count(sample.autonomous_merged_prs, "autonomous merge"),
    hours: decimal(sample.active_agent_hours),
    coverage: [
      count(sample.active_agents, "active agent"),
      `${known}/${total} merges classified`,
      count(sample.missing_intervals, "missing interval"),
      count(sample.untracked_merges, "untracked merge"),
      count(sample.unknown_author, "unknown author"),
      sparse && "Sparse",
      !sample.active_agent_hours && "No measured hours",
    ]
      .filter(Boolean)
      .join(" · "),
  };
}

function pointsFor(series: Series) {
  return series.buckets.map((bucket) => {
    const sample = series.rolling ? bucket.rolling : bucket.sample;
    const metrics = sample && measurements(sample);
    const range = sample
      ? period(sample)
      : `Ending ${formatCompactUtc(bucket.sample.to)}`;
    const label = `${range}${bucket.is_partial ? " · Partial bucket" : ""}`;
    return {
      label: `${label} · ${metrics?.rate ?? "Insufficient lookback"}`,
      tick: formatBucketTickUtc(
        bucket.sample.to,
        series.bucket === "month" ? "day" : series.bucket,
      ),
      value: metrics?.value ?? null,
      sparse: metrics?.sparse ?? false,
      partial: bucket.is_partial,
      range: label,
      sample,
      metrics,
    };
  });
}

function ProductivitySeries({
  series,
  summary,
}: {
  series: Series;
  summary: Sample;
}) {
  const points = useMemo(() => pointsFor(series), [series]);
  const [index, setIndex] = useState<number | null>(null);
  const [details, setDetails] = useState<ContributorScope | null>(null);
  const selected = Math.min(index ?? points.length - 1, points.length - 1);
  const point = points[selected];
  const selectedSample = point?.sample;
  const metrics = measurements(summary);
  function inspect(sample: Sample) {
    if (!series.revision) return;
    setDetails({
      ...(series.repo && { repo: series.repo }),
      ...(series.agent && { agent: series.agent }),
      ...(series.rolling && { rolling: series.rolling }),
      from: series.from,
      to: series.to,
      bucket: series.bucket,
      sample_from: sample.from,
      sample_to: sample.to,
      revision: series.revision,
    });
  }
  return (
    <div className={chart["container"]}>
      <div className={styles["metricCard"]} data-testid="productivity-summary">
        <span className={styles["metricLabel"]}>
          Full window · {period(summary)}
        </span>
        <strong className={styles["metricValue"]}>
          {metrics.rate} autonomous PRs / active agent-hour
        </strong>
        <span>
          {metrics.numerator} / {metrics.hours} measured hours ·{" "}
          {formatPercent(summary.autonomous_share)} of classified merges
          autonomous
        </span>
        <span className={styles["metricSubtext"]}>{metrics.coverage}</span>
        <span className={styles["metricSubtext"]}>
          Author {decimal(summary.author_hours)} h · Reviewer{" "}
          {decimal(summary.reviewer_hours)} h (may overlap)
          {" · "}
          {series.evaluated} records evaluated
          {series.unverified_merge_time != null &&
            ` · ${count(series.unverified_merge_time, "undated candidate")} across scope, outside window`}
        </span>
        <button
          type="button"
          className={styles["unitButton"]}
          disabled={!series.revision}
          onClick={() => inspect(summary)}
        >
          Full-window contributors
        </button>
      </div>
      {point && (
        <>
          <div className={styles["description"]}>
            {series.rolling
              ? `Trailing ${series.rolling} at each bucket end`
              : `Per UTC ${series.bucket}`}{" "}
            · Hollow points mark partial buckets or sparse samples (under 10
            classified merges). Gaps mean unavailable rates. Use the slider or
            arrow keys to inspect.
          </div>
          <ScorecardTrend
            label="autonomous PRs per active agent-hour"
            points={points}
            selected={selected}
            onSelect={setIndex}
          />
          <div
            className={chart["inspector"]}
            aria-live="polite"
            data-testid="productivity-inspector"
          >
            <strong>{point.range}</strong>
            {selectedSample && point.metrics ? (
              <>
                <span className={chart["inspectorMetrics"]}>
                  {point.metrics.rate} PRs / active agent-hour ·{" "}
                  {point.metrics.numerator} / {point.metrics.hours} measured
                  hours · {point.metrics.coverage}
                </span>
                <button
                  type="button"
                  className={styles["unitButton"]}
                  disabled={!series.revision}
                  onClick={() => inspect(selectedSample)}
                >
                  Period contributors
                </button>
              </>
            ) : (
              "Unavailable · Insufficient lookback"
            )}
          </div>
          <details className={chart["tableDisclosure"]}>
            <summary className={chart["tableSummary"]}>
              Productivity data table
            </summary>
            <DataTable
              caption="Autonomous delivery by period"
              className={chart["tableScroll"] ?? ""}
            >
              <thead>
                <tr>
                  <th scope="col">UTC interval</th>
                  <th scope="col">PRs / active agent-hour</th>
                  <th scope="col">Autonomous merges</th>
                  <th scope="col">Measured hours</th>
                  <th scope="col">Sample and coverage</th>
                </tr>
              </thead>
              <tbody>
                {points.map((row, i) => (
                  <tr
                    key={row.range}
                    className={selected === i ? chart["rowActive"] : undefined}
                  >
                    <th scope="row">{row.range}</th>
                    <td className={dataTableClasses.numeric}>
                      {row.metrics?.rate ?? "Unavailable"}
                    </td>
                    <td className={dataTableClasses.numeric}>
                      {row.sample?.autonomous_merged_prs ?? "—"}
                    </td>
                    <td className={dataTableClasses.numeric}>
                      {row.metrics?.hours ?? "—"}
                    </td>
                    <td>{row.metrics?.coverage ?? "Insufficient lookback"}</td>
                  </tr>
                ))}
              </tbody>
            </DataTable>
          </details>
        </>
      )}
      {details && (
        <ProductivityContributors
          key={JSON.stringify(details)}
          scope={details}
          onClose={() => setDetails(null)}
        />
      )}
    </div>
  );
}

export function ProductivityPanel({
  scope,
  bucket,
  rolling,
}: {
  scope: TrendScope;
  bucket: TrendBucket;
  rolling: string | null;
}) {
  const {
    data,
    errorMessage: error,
    refresh,
  } = useScopedSnapshot({
    scopeKey: `${bucket}:${rolling}`,
    refreshKey: scope,
    networkErrorMessage: "Unable to reach telemetry",
    load: async () => {
      const result = await apiClient.GET("/v1/kpis/active-throughput", {
        params: { query: { ...scope, bucket, ...(rolling && { rolling }) } },
      });
      return kpiSnapshot(result);
    },
  });
  return (
    <Panel
      title="Autonomous productivity"
      subtitle="Unlike PRs per clock hour, this divides verified autonomous merges by active time summed across agents, counting overlaps once per agent. Reviews and unfinished work count; idle time, polling, queues, remote CI and human waits do not."
    >
      {scope.agent && (
        <p className={styles["scopeNote"]}>
          Contribution view: authored merges divided by this agent’s own
          execution, including reviews. Not a ranking.
        </p>
      )}
      {error && (
        <StateNotice
          kind="error"
          title={
            data ? "Productivity refresh failed" : "Unable to load productivity"
          }
          description={error}
          onRetry={() => void refresh()}
          retryLabel="Retry productivity"
        />
      )}
      {!data ? (
        !error && <StateNotice kind="loading" title="Loading productivity" />
      ) : data.truncated ? (
        <StateNotice
          kind="empty"
          title="Productivity truncated"
          description={`${data.evaluated} records evaluated. Narrow the time range or scope for exact results.`}
        />
      ) : !data.summary || data.evaluated === 0 ? (
        <StateNotice kind="empty" title="No productivity evidence" />
      ) : (
        <ProductivitySeries series={data} summary={data.summary} />
      )}
    </Panel>
  );
}
