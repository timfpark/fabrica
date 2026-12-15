import { useMemo, useRef, useState } from "react";
import type { KeyboardEvent } from "react";
import { DataTable, dataTableClasses, StateNotice } from "../components";
import { cx } from "../lib/cx";
import {
  computeThroughputBarLayout,
  formatThroughputRate,
} from "./throughputGeometry";
import type { ThroughputSeriesResponse } from "./throughputGeometry";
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

  const [hoveredIndex, setHoveredIndex] = useState<number | null>(null);
  const [focusedIndex, setFocusedIndex] = useState<number | null>(null);
  const [pinnedIndex, setPinnedIndex] = useState<number | null>(null);

  const hitTargetRefs = useRef<Array<SVGRectElement | null>>([]);

  const maxIdx = layout.bars.length - 1;
  const clampedHovered =
    hoveredIndex !== null && hoveredIndex <= maxIdx ? hoveredIndex : null;
  const clampedFocused =
    focusedIndex !== null && focusedIndex <= maxIdx ? focusedIndex : null;
  const clampedPinned =
    pinnedIndex !== null && pinnedIndex <= maxIdx ? pinnedIndex : null;

  const activeIndex = clampedHovered ?? clampedFocused ?? clampedPinned;
  const activeBar =
    activeIndex !== null ? (layout.bars[activeIndex] ?? null) : null;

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

  function handleTogglePin(index: number): void {
    setPinnedIndex((current) => (current === index ? null : index));
  }

  function handleBucketKeyDown(
    event: KeyboardEvent<SVGRectElement>,
    index: number,
  ): void {
    if (event.key === "Enter" || event.key === " ") {
      event.preventDefault();
      handleTogglePin(index);
      return;
    }
    if (event.key === "ArrowLeft") {
      event.preventDefault();
      const prevIdx = Math.max(0, index - 1);
      hitTargetRefs.current[prevIdx]?.focus();
      return;
    }
    if (event.key === "ArrowRight") {
      event.preventDefault();
      const nextIdx = Math.min(layout.bars.length - 1, index + 1);
      hitTargetRefs.current[nextIdx]?.focus();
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
                  const isActive = activeIndex === bar.index;
                  const isDimmed =
                    activeIndex !== null && activeIndex !== bar.index;
                  const isPinned = clampedPinned === bar.index;
                  const bucketSummary = `${bar.intervalLabel}: ${formatCount(bar.total)} merged (${formatCount(bar.autonomous)} autonomous, ${formatCount(bar.human)} human-merged)${bar.bucket.is_partial ? ", partial bucket clipped by window bounds" : ""}`;

                  return (
                    <g key={bar.bucket.bucket_start}>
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
                          hitTargetRefs.current[bar.index] = el;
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
                        onMouseEnter={() => setHoveredIndex(bar.index)}
                        onMouseLeave={() => setHoveredIndex(null)}
                        onFocus={() => setFocusedIndex(bar.index)}
                        onBlur={() => setFocusedIndex(null)}
                        onClick={() => handleTogglePin(bar.index)}
                        onKeyDown={(event) =>
                          handleBucketKeyDown(event, bar.index)
                        }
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
                        activeIndex === bar.index && styles["rowActive"],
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
