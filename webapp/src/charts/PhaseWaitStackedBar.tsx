import { useMemo, useState } from "react";
import { DataTable, dataTableClasses, StateNotice } from "../components";
import { cx } from "../lib/cx";
import { formatDurationMs, formatPercent } from "../lib/format";
import { computePhaseWaitBarLayout } from "./phaseWaitGeometry";
import type { PhaseBreakdownSummary, PhaseBucket } from "./phaseWaitGeometry";
import styles from "./PhaseWaitStackedBar.module.css";

export interface PhaseWaitStackedBarProps {
  readonly breakdown: PhaseBreakdownSummary;
}

const BUCKET_CLASS_MAP: Readonly<Record<PhaseBucket, string | undefined>> = {
  pre_claim_triage_wait: styles["phaseTriage"],
  pre_claim_backlog_wait: styles["phaseBacklog"],
  active_agent_execution: styles["phaseExecution"],
  remote_ci_wait: styles["phaseCi"],
  peer_review_queue_wait: styles["phaseReview"],
  human_wait: styles["phaseHuman"],
  unattributed_gap: styles["phaseGap"],
};

export function PhaseWaitStackedBar({ breakdown }: PhaseWaitStackedBarProps) {
  const layout = useMemo(
    () => computePhaseWaitBarLayout(breakdown),
    [breakdown],
  );

  const [hoveredBucket, setHoveredBucket] = useState<PhaseBucket | null>(null);
  const [pinnedBucket, setPinnedBucket] = useState<PhaseBucket | null>(null);

  const activeBucket = hoveredBucket ?? pinnedBucket;
  const activeEntry =
    activeBucket !== null
      ? (layout.buckets.find((entry) => entry.bucket === activeBucket) ?? null)
      : null;

  const rework = breakdown.rework_ms;

  const svgAriaLabel = useMemo(() => {
    if (layout.totalMeanMs <= 0) {
      return "7-bucket phase-wait breakdown chart: no phase durations recorded";
    }
    const summaryParts = layout.segments.map(
      (segment) =>
        `${segment.label} ${formatDurationMs(segment.meanMs)} (${formatPercent(segment.share)})`,
    );
    return `7-bucket additive mean phase-wait breakdown totaling ${formatDurationMs(layout.totalMeanMs)}: ${summaryParts.join(", ")}`;
  }, [layout]);

  function handleTogglePin(bucket: PhaseBucket): void {
    setPinnedBucket((current) => (current === bucket ? null : bucket));
  }

  return (
    <div className={styles["container"]}>
      {layout.totalMeanMs <= 0 ? (
        <StateNotice
          kind="empty"
          title="No phase-wait breakdown recorded"
          description="No reconciled issue lifecycles with positive phase durations exist for this scope and time window."
        />
      ) : (
        <div className={styles["chartWrap"]}>
          <svg
            className={styles["svg"]}
            viewBox={`0 0 ${layout.viewBoxWidth} ${layout.viewBoxHeight}`}
            preserveAspectRatio="none"
            role="img"
            aria-label={svgAriaLabel}
          >
            <rect
              x={0}
              y={layout.barY}
              width={layout.viewBoxWidth}
              height={layout.barHeight}
              rx={4}
              ry={4}
              className={styles["track"]}
            />
            {layout.segments.map((segment) => {
              const isSelected = activeBucket === segment.bucket;
              const isDimmed =
                activeBucket !== null && activeBucket !== segment.bucket;
              return (
                <rect
                  key={segment.bucket}
                  x={segment.x}
                  y={layout.barY}
                  width={segment.width}
                  height={layout.barHeight}
                  className={cx(
                    styles["segment"],
                    BUCKET_CLASS_MAP[segment.bucket],
                    isDimmed && styles["segmentDimmed"],
                    isSelected && styles["segmentActive"],
                  )}
                  onMouseEnter={() => setHoveredBucket(segment.bucket)}
                  onMouseLeave={() => setHoveredBucket(null)}
                >
                  <title>
                    {`${segment.label}: ${formatDurationMs(segment.meanMs)} (${formatPercent(segment.share)})`}
                  </title>
                </rect>
              );
            })}
            {layout.segments.slice(1).map((segment) => (
              <line
                key={`divider-${segment.bucket}`}
                x1={segment.x}
                y1={layout.barY}
                x2={segment.x}
                y2={layout.barY + layout.barHeight}
                className={styles["divider"]}
              />
            ))}
          </svg>

          <div
            className={styles["inspector"]}
            aria-live="polite"
            data-testid="phase-wait-inspector"
          >
            {activeEntry !== null ? (
              <>
                <span className={styles["inspectorTitle"]}>
                  <span
                    className={cx(
                      styles["swatch"],
                      BUCKET_CLASS_MAP[activeEntry.bucket],
                    )}
                    aria-hidden="true"
                  />
                  {activeEntry.label}
                </span>
                <div className={styles["inspectorMetrics"]}>
                  <span>{`Mean ${formatDurationMs(activeEntry.meanMs)} (${formatPercent(activeEntry.share)})`}</span>
                  <span>{`p50 ${formatDurationMs(activeEntry.distribution.p50_ms)}`}</span>
                  <span>{`p90 ${formatDurationMs(activeEntry.distribution.p90_ms)}`}</span>
                  <span>{`p95 ${formatDurationMs(activeEntry.distribution.p95_ms)}`}</span>
                  <span>{`n=${activeEntry.distribution.count}`}</span>
                </div>
              </>
            ) : (
              <>
                <span className={styles["inspectorTitle"]}>
                  Total additive mean across 7 phase buckets
                </span>
                <div className={styles["inspectorMetrics"]}>
                  <span>{formatDurationMs(layout.totalMeanMs)}</span>
                  <span>Select or hover a phase bucket to inspect</span>
                </div>
              </>
            )}
          </div>

          <ul className={styles["legend"]} aria-label="Phase-wait legend">
            {layout.buckets.map((entry) => {
              const isSelected = activeBucket === entry.bucket;
              return (
                <li key={entry.bucket}>
                  <button
                    type="button"
                    className={cx(
                      styles["legendButton"],
                      isSelected && styles["legendButtonActive"],
                    )}
                    aria-pressed={pinnedBucket === entry.bucket}
                    onMouseEnter={() => setHoveredBucket(entry.bucket)}
                    onMouseLeave={() => setHoveredBucket(null)}
                    onFocus={() => setHoveredBucket(entry.bucket)}
                    onBlur={() => setHoveredBucket(null)}
                    onClick={() => handleTogglePin(entry.bucket)}
                  >
                    <span
                      className={cx(
                        styles["swatch"],
                        BUCKET_CLASS_MAP[entry.bucket],
                      )}
                      aria-hidden="true"
                    />
                    <span>{entry.shortLabel}</span>
                    <span className={styles["legendValue"]}>
                      {formatPercent(entry.share)}
                    </span>
                  </button>
                </li>
              );
            })}
          </ul>
        </div>
      )}

      <DataTable caption="7-bucket wall-clock phase-wait distributions">
        <thead>
          <tr>
            <th scope="col">Phase bucket</th>
            <th scope="col" className={dataTableClasses.numeric}>
              Mean
            </th>
            <th scope="col" className={dataTableClasses.numeric}>
              Share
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
            <th scope="col" className={dataTableClasses.numeric}>
              Samples
            </th>
          </tr>
        </thead>
        <tbody>
          {layout.buckets.map((entry) => (
            <tr
              key={entry.bucket}
              className={cx(
                activeBucket === entry.bucket && styles["rowActive"],
              )}
            >
              <td>
                <span className={styles["bucketCell"]}>
                  <span
                    className={cx(
                      styles["swatch"],
                      BUCKET_CLASS_MAP[entry.bucket],
                    )}
                    aria-hidden="true"
                  />
                  {entry.label}
                </span>
              </td>
              <td className={dataTableClasses.numeric}>
                {formatDurationMs(entry.distribution.mean_ms)}
              </td>
              <td className={dataTableClasses.numeric}>
                {layout.totalMeanMs > 0 ? formatPercent(entry.share) : "—"}
              </td>
              <td className={dataTableClasses.numeric}>
                {formatDurationMs(entry.distribution.p50_ms)}
              </td>
              <td className={dataTableClasses.numeric}>
                {formatDurationMs(entry.distribution.p90_ms)}
              </td>
              <td className={dataTableClasses.numeric}>
                {formatDurationMs(entry.distribution.p95_ms)}
              </td>
              <td className={dataTableClasses.numeric}>
                {entry.distribution.count}
              </td>
            </tr>
          ))}
        </tbody>
      </DataTable>

      <aside
        className={styles["reworkCallout"]}
        aria-label="Orthogonal rework duration"
        data-testid="rework-callout"
      >
        <div className={styles["reworkHeader"]}>
          <h3 className={styles["reworkTitle"]}>
            Rework time (orthogonal to stacked bar)
          </h3>
          <p className={styles["reworkNote"]}>
            Measured separately across Stage 5 rework cycles so it is never
            double-counted inside the 7-bucket wall-clock breakdown above.
          </p>
        </div>
        <div className={styles["reworkStats"]}>
          <div className={styles["reworkStatItem"]}>
            <span className={styles["reworkStatLabel"]}>Mean</span>
            <span>{formatDurationMs(rework.mean_ms)}</span>
          </div>
          <div className={styles["reworkStatItem"]}>
            <span className={styles["reworkStatLabel"]}>p50</span>
            <span>{formatDurationMs(rework.p50_ms)}</span>
          </div>
          <div className={styles["reworkStatItem"]}>
            <span className={styles["reworkStatLabel"]}>p90</span>
            <span>{formatDurationMs(rework.p90_ms)}</span>
          </div>
          <div className={styles["reworkStatItem"]}>
            <span className={styles["reworkStatLabel"]}>p95</span>
            <span>{formatDurationMs(rework.p95_ms)}</span>
          </div>
          <div className={styles["reworkStatItem"]}>
            <span className={styles["reworkStatLabel"]}>Samples</span>
            <span>{rework.count}</span>
          </div>
        </div>
      </aside>
    </div>
  );
}
