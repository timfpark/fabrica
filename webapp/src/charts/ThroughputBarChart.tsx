import { useMemo, useRef, useState } from "react";
import type { KeyboardEvent } from "react";
import { DataTable, dataTableClasses, StateNotice } from "../components";
import { cx } from "../lib/cx";
import {
  computeThroughputBarLayout,
  formatThroughputRate,
} from "./throughputGeometry";
import type {
  ThroughputBarGeometry,
  ThroughputSeriesResponse,
} from "./throughputGeometry";
import styles from "./ThroughputBarChart.module.css";

export interface ThroughputBarChartProps {
  readonly series: ThroughputSeriesResponse;
}

const COUNT_FORMATTER = new Intl.NumberFormat("en-US", {
  maximumFractionDigits: 0,
});

function formatCount(value: number): string {
  if (!Number.isFinite(value)) {
    return "0";
  }
  return COUNT_FORMATTER.format(value);
}

export function ThroughputBarChart({ series }: ThroughputBarChartProps) {
  const layout = useMemo(
    () => computeThroughputBarLayout(series.buckets, series.bucket),
    [series.buckets, series.bucket],
  );

  const [hoveredBucketStart, setHoveredBucketStart] = useState<string | null>(
    null,
  );
  const [focusedBucketStart, setFocusedBucketStart] = useState<string | null>(
    null,
  );
  const [pinnedBucketStart, setPinnedBucketStart] = useState<string | null>(
    null,
  );

  const hitTargetRefs = useRef<Map<string, SVGRectElement>>(new Map());

  const barsByStart = useMemo(() => {
    const map = new Map<string, ThroughputBarGeometry>();
    for (const bar of layout.bars) {
      map.set(bar.bucket.bucket_start, bar);
    }
    return map;
  }, [layout.bars]);

  const [prevBuckets, setPrevBuckets] = useState(series.buckets);
  if (prevBuckets !== series.buckets) {
    setPrevBuckets(series.buckets);
    if (hoveredBucketStart !== null && !barsByStart.has(hoveredBucketStart)) {
      setHoveredBucketStart(null);
    }
    if (focusedBucketStart !== null && !barsByStart.has(focusedBucketStart)) {
      setFocusedBucketStart(null);
    }
    if (pinnedBucketStart !== null && !barsByStart.has(pinnedBucketStart)) {
      setPinnedBucketStart(null);
    }
  }

  const resolvedHoveredStart =
    hoveredBucketStart !== null && barsByStart.has(hoveredBucketStart)
      ? hoveredBucketStart
      : null;
  const resolvedFocusedStart =
    focusedBucketStart !== null && barsByStart.has(focusedBucketStart)
      ? focusedBucketStart
      : null;
  const resolvedPinnedStart =
    pinnedBucketStart !== null && barsByStart.has(pinnedBucketStart)
      ? pinnedBucketStart
      : null;

  const activeBucketStart =
    resolvedHoveredStart ?? resolvedFocusedStart ?? resolvedPinnedStart;
  const activeBar =
    activeBucketStart !== null
      ? (barsByStart.get(activeBucketStart) ?? null)
      : null;

  const headlineRate = formatThroughputRate(
    series.rate_per_bucket,
    series.bucket,
  );

  const svgAriaLabel = useMemo(() => {
    if (layout.bars.length === 0 || series.total_merged_prs <= 0) {
      return `Merged PR throughput chart by ${series.bucket}: no merged PRs recorded`;
    }
    return `Merged PR throughput stacked bar chart by ${series.bucket}: ${formatCount(series.total_merged_prs)} total merged PRs (${formatCount(series.total_autonomous_merged_prs)} autonomous, ${formatCount(series.total_human_merged_prs)} human-merged) across ${layout.bars.length} UTC ${series.bucket} buckets at ${headlineRate}`;
  }, [layout.bars.length, series, headlineRate]);

  function handleTogglePin(bucketStart: string): void {
    setPinnedBucketStart((current) =>
      current === bucketStart ? null : bucketStart,
    );
  }

  function handleBucketKeyDown(
    event: KeyboardEvent<SVGRectElement>,
    bar: ThroughputBarGeometry,
  ): void {
    if (event.key === "Enter" || event.key === " ") {
      event.preventDefault();
      handleTogglePin(bar.bucket.bucket_start);
      return;
    }
    if (event.key === "ArrowLeft") {
      event.preventDefault();
      const prevBar = layout.bars[Math.max(0, bar.index - 1)];
      if (prevBar !== undefined) {
        hitTargetRefs.current.get(prevBar.bucket.bucket_start)?.focus();
      }
      return;
    }
    if (event.key === "ArrowRight") {
      event.preventDefault();
      const nextBar =
        layout.bars[Math.min(layout.bars.length - 1, bar.index + 1)];
      if (nextBar !== undefined) {
        hitTargetRefs.current.get(nextBar.bucket.bucket_start)?.focus();
      }
    }
  }

  return (
    <div className={styles["container"]} data-testid="throughput-bar-chart">
      <div className={styles["headlineRow"]}>
        <div className={styles["headlinePrimary"]}>
          <span
            className={styles["headlineRate"]}
            data-testid="throughput-headline-rate"
          >
            {headlineRate}
          </span>
          <span
            className={styles["headlineTotal"]}
            data-testid="throughput-total-merged"
          >
            {`${formatCount(series.total_merged_prs)} merged ${series.total_merged_prs === 1 ? "PR" : "PRs"}`}
          </span>
        </div>

        <div className={styles["pills"]}>
          <span
            className={styles["pill"]}
            data-testid="throughput-autonomous-pill"
          >
            <span
              className={cx(styles["swatch"], styles["swatchAutonomous"])}
              aria-hidden="true"
            />
            <span>{`${formatCount(series.total_autonomous_merged_prs)} autonomous`}</span>
          </span>
          <span
            className={cx(styles["pill"], styles["pillHuman"])}
            data-testid="throughput-human-pill"
          >
            <span
              className={cx(styles["swatch"], styles["swatchHuman"])}
              aria-hidden="true"
            />
            <span>{`${formatCount(series.total_human_merged_prs)} human-merged`}</span>
          </span>
        </div>
      </div>

      {layout.bars.length === 0 || series.total_merged_prs <= 0 ? (
        <StateNotice
          kind="empty"
          title="No merged pull requests in this window"
          description="Zero pull requests were merged for this scope and time window."
        />
      ) : (
        <div className={styles["chartWrap"]}>
          <div className={styles["plotGrid"]}>
            <div
              className={styles["yAxis"]}
              aria-hidden="true"
              data-testid="throughput-y-axis"
            >
              <span>{formatCount(layout.yAxisMax)}</span>
              {layout.yAxisMid !== null ? (
                <span>{formatCount(layout.yAxisMid)}</span>
              ) : null}
              <span>0</span>
            </div>

            <div className={styles["plotColumn"]}>
              <svg
                className={styles["svg"]}
                viewBox={`0 0 ${layout.viewBoxWidth} ${layout.viewBoxHeight}`}
                preserveAspectRatio="none"
                // oxlint-disable-next-line jsx-a11y/prefer-tag-over-role -- SVG container cannot use HTML <fieldset>; ARIA role="group" is required for focusable SVG bucket controls (ADR 0009/0018).
                role="group"
                aria-label={svgAriaLabel}
              >
                {layout.gridLines.map((gridLine) => (
                  <line
                    key={`grid-${gridLine.value}-${gridLine.y}`}
                    x1={0}
                    y1={gridLine.y}
                    x2={layout.viewBoxWidth}
                    y2={gridLine.y}
                    className={cx(
                      styles["gridLine"],
                      gridLine.value === 0 && styles["baseline"],
                    )}
                    vectorEffect="non-scaling-stroke"
                  />
                ))}

                {layout.bars.map((bar) => {
                  const bucketStart = bar.bucket.bucket_start;
                  const isActive = activeBucketStart === bucketStart;
                  const isDimmed =
                    activeBucketStart !== null &&
                    activeBucketStart !== bucketStart;
                  const isPinned = resolvedPinnedStart === bucketStart;
                  const bucketSummary = `${bar.intervalLabel}: ${formatCount(bar.total)} merged (${formatCount(bar.autonomous)} autonomous, ${formatCount(bar.human)} human-merged)${bar.bucket.is_partial ? ", partial bucket clipped by window bounds" : ""}`;

                  return (
                    <g key={bucketStart}>
                      {isActive ? (
                        <rect
                          x={bar.slotX}
                          y={layout.paddingTop}
                          width={bar.slotWidth}
                          height={layout.plotHeight}
                          className={styles["slotHighlight"]}
                        />
                      ) : null}

                      {bar.autonomousHeight > 0 ? (
                        <rect
                          x={bar.barX}
                          y={bar.autonomousY}
                          width={bar.barWidth}
                          height={bar.autonomousHeight}
                          className={cx(
                            styles["barSegment"],
                            styles["barAutonomous"],
                            isDimmed && styles["barDimmed"],
                            isActive && styles["barActive"],
                          )}
                        />
                      ) : null}

                      {bar.humanHeight > 0 ? (
                        <rect
                          x={bar.barX}
                          y={bar.humanY}
                          width={bar.barWidth}
                          height={bar.humanHeight}
                          className={cx(
                            styles["barSegment"],
                            styles["barHuman"],
                            isDimmed && styles["barDimmed"],
                            isActive && styles["barActive"],
                          )}
                        />
                      ) : null}

                      <rect
                        ref={(el) => {
                          if (el !== null) {
                            hitTargetRefs.current.set(bucketStart, el);
                          } else {
                            hitTargetRefs.current.delete(bucketStart);
                          }
                        }}
                        x={bar.slotX}
                        y={0}
                        width={bar.slotWidth}
                        height={layout.viewBoxHeight}
                        // oxlint-disable-next-line jsx-a11y/prefer-tag-over-role -- SVG <rect> hit target cannot use HTML <button> inside <svg>; ARIA role="button" + keyboard handlers expose bucket pinning (ADR 0009/0018).
                        role="button"
                        tabIndex={0}
                        aria-label={bucketSummary}
                        aria-pressed={isPinned}
                        data-testid={`throughput-bucket-${bar.index}`}
                        className={styles["hitTarget"]}
                        onMouseEnter={() => setHoveredBucketStart(bucketStart)}
                        onMouseLeave={() =>
                          setHoveredBucketStart((current) =>
                            current === bucketStart ? null : current,
                          )
                        }
                        onFocus={() => setFocusedBucketStart(bucketStart)}
                        onBlur={() =>
                          setFocusedBucketStart((current) =>
                            current === bucketStart ? null : current,
                          )
                        }
                        onClick={() => handleTogglePin(bucketStart)}
                        onKeyDown={(event) => handleBucketKeyDown(event, bar)}
                      >
                        <title>{bucketSummary}</title>
                      </rect>
                    </g>
                  );
                })}
              </svg>

              <div
                className={styles["xAxis"]}
                aria-hidden="true"
                data-testid="throughput-x-axis"
              >
                <span className={styles["xTickStart"]}>
                  {layout.xTicks.start ?? ""}
                </span>
                <span className={styles["xTickMid"]}>
                  {layout.xTicks.mid ?? ""}
                </span>
                <span className={styles["xTickEnd"]}>
                  {layout.xTicks.end ?? ""}
                </span>
              </div>
            </div>
          </div>

          <div
            className={styles["inspector"]}
            aria-live="polite"
            data-testid="throughput-inspector"
          >
            {activeBar !== null ? (
              <>
                <div className={styles["inspectorTitleGroup"]}>
                  <span className={styles["inspectorTitle"]}>
                    {activeBar.intervalLabel}
                  </span>
                  {activeBar.bucket.is_partial ? (
                    <span
                      className={styles["partialBadge"]}
                      data-testid="throughput-partial-note"
                    >
                      Partial bucket (clipped by window bounds)
                    </span>
                  ) : null}
                </div>
                <div className={styles["inspectorMetrics"]}>
                  <span>{`Total ${formatCount(activeBar.total)}`}</span>
                  <span>{`Autonomous ${formatCount(activeBar.autonomous)}`}</span>
                  <span>{`Human-merged ${formatCount(activeBar.human)}`}</span>
                </div>
              </>
            ) : (
              <>
                <span className={styles["inspectorTitle"]}>
                  {`${formatCount(layout.bars.length)} UTC ${series.bucket} ${layout.bars.length === 1 ? "bucket" : "buckets"}`}
                </span>
                <div className={styles["inspectorMetrics"]}>
                  <span>{`Peak ${formatCount(layout.maxCount)} / ${series.bucket}`}</span>
                  <span>Select, hover, or focus a bucket to inspect</span>
                </div>
              </>
            )}
          </div>

          <details className={styles["tableDisclosure"]}>
            <summary className={styles["tableSummary"]}>
              {`Bucket breakdown table (${formatCount(layout.bars.length)} UTC ${series.bucket} ${layout.bars.length === 1 ? "bucket" : "buckets"})`}
            </summary>
            <div className={styles["tableScroll"]}>
              <DataTable
                caption={`UTC ${series.bucket} merge throughput breakdown`}
              >
                <thead>
                  <tr>
                    <th scope="col">Bucket (UTC)</th>
                    <th scope="col">Coverage</th>
                    <th scope="col" className={dataTableClasses.numeric}>
                      Autonomous
                    </th>
                    <th scope="col" className={dataTableClasses.numeric}>
                      Human-merged
                    </th>
                    <th scope="col" className={dataTableClasses.numeric}>
                      Total
                    </th>
                  </tr>
                </thead>
                <tbody>
                  {layout.bars.map((bar) => (
                    <tr
                      key={bar.bucket.bucket_start}
                      className={cx(
                        activeBucketStart === bar.bucket.bucket_start &&
                          styles["rowActive"],
                      )}
                    >
                      <td className={dataTableClasses.mono}>
                        {bar.intervalLabel}
                      </td>
                      <td>
                        {bar.bucket.is_partial ? (
                          <span className={styles["partialBadge"]}>
                            Partial
                          </span>
                        ) : (
                          <span className={styles["completeLabel"]}>Full</span>
                        )}
                      </td>
                      <td className={dataTableClasses.numeric}>
                        {formatCount(bar.autonomous)}
                      </td>
                      <td className={dataTableClasses.numeric}>
                        {formatCount(bar.human)}
                      </td>
                      <td className={dataTableClasses.numeric}>
                        {formatCount(bar.total)}
                      </td>
                    </tr>
                  ))}
                </tbody>
              </DataTable>
            </div>
          </details>
        </div>
      )}
    </div>
  );
}
