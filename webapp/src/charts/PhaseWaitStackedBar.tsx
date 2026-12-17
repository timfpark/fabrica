import { useMemo, useState } from "react";
import { DataTable, dataTableClasses, StateNotice } from "../components";
import { cx } from "../lib/cx";
import { formatDurationMs, formatPercent } from "../lib/format";
import { computePhaseWaitBarLayout } from "./phaseWaitGeometry";
import type {
  DurationDistribution,
  PhaseBreakdownSummary,
  PhaseWaitBucketId,
} from "./phaseWaitGeometry";
import styles from "./PhaseWaitStackedBar.module.css";

export interface PhaseWaitStackedBarProps {
  readonly breakdown: PhaseBreakdownSummary;
  readonly mergedPrs?: number | undefined;
}

const BUCKET_CLASS_MAP: Readonly<
  Record<PhaseWaitBucketId, string | undefined>
> = {
  pre_claim_triage_wait: styles["phaseTriage"],
  pre_claim_backlog_wait: styles["phaseBacklog"],
  first_pass_active_agent_execution: styles["phaseExecution"],
  first_pass_remote_ci_wait: styles["phaseCi"],
  first_pass_peer_review_queue_wait: styles["phaseReview"],
  rework: styles["phaseRework"],
  human_wait: styles["phaseHuman"],
  unattributed_gap: styles["phaseGap"],
};

const COUNT_FORMATTER = new Intl.NumberFormat("en-US", {
  maximumFractionDigits: 0,
});

function formatCount(value: number): string {
  if (!Number.isFinite(value)) {
    return "0";
  }
  return COUNT_FORMATTER.format(value);
}

function formatDiagnosticMean(
  distribution: DurationDistribution | undefined,
): string {
  if (
    distribution === undefined ||
    distribution.count <= 0 ||
    distribution.mean_ms === null ||
    distribution.mean_ms === undefined
  ) {
    return "unavailable";
  }
  return `${formatDurationMs(distribution.mean_ms)} (n=${formatCount(distribution.count)})`;
}

export function PhaseWaitStackedBar({
  breakdown,
  mergedPrs,
}: PhaseWaitStackedBarProps) {
  const layout = useMemo(
    () => computePhaseWaitBarLayout(breakdown),
    [breakdown],
  );

  const [hoveredBucket, setHoveredBucket] = useState<PhaseWaitBucketId | null>(
    null,
  );
  const [pinnedBucket, setPinnedBucket] = useState<PhaseWaitBucketId | null>(
    null,
  );

  const activeBucket = hoveredBucket ?? pinnedBucket;
  const activeEntry =
    activeBucket !== null
      ? (layout.buckets.find((entry) => entry.bucket === activeBucket) ?? null)
      : null;

  const excludedUntrackedCount =
    mergedPrs !== undefined && mergedPrs > layout.sampledCount
      ? mergedPrs - layout.sampledCount
      : 0;

  const scopeBannerText = useMemo(() => {
    if (layout.attributionStatus === "incomplete") {
      if (excludedUntrackedCount > 0 && mergedPrs !== undefined) {
        return `Sampled ${formatCount(layout.sampledCount)} of ${formatCount(mergedPrs)} merged ${mergedPrs === 1 ? "issue" : "issues"} with reconciled phase telemetry (${formatCount(excludedUntrackedCount)} pre-telemetry excluded to prevent zero-dilution).`;
      }
      if (layout.sampledCount > 0) {
        return `Sampled ${formatCount(layout.sampledCount)} merged ${layout.sampledCount === 1 ? "issue" : "issues"} with reconciled phase telemetry.`;
      }
      return null;
    }

    if (layout.sampledCount <= 0) {
      return null;
    }

    if (excludedUntrackedCount > 0 && mergedPrs !== undefined) {
      return `Per-issue means over ${formatCount(layout.sampledCount)} of ${formatCount(mergedPrs)} merged issues with reconciled phase telemetry (${formatCount(excludedUntrackedCount)} pre-telemetry excluded to prevent zero-dilution). Cumulative tracked time: ${formatDurationMs(layout.totalCumulativeMs)}.`;
    }

    return `Per-issue means over ${formatCount(layout.sampledCount)} merged ${layout.sampledCount === 1 ? "issue" : "issues"} with reconciled phase telemetry. Cumulative tracked time: ${formatDurationMs(layout.totalCumulativeMs)}.`;
  }, [
    excludedUntrackedCount,
    layout.attributionStatus,
    layout.sampledCount,
    layout.totalCumulativeMs,
    mergedPrs,
  ]);

  const svgAriaLabel = useMemo(() => {
    if (layout.totalMeanMs <= 0) {
      return "8-bucket phase-wait breakdown chart: no phase durations recorded";
    }
    const summaryParts = layout.segments.map(
      (segment) =>
        `${segment.label} ${formatDurationMs(segment.meanMs)} (${formatPercent(segment.share)})`,
    );
    return `8-bucket additive mean phase-wait breakdown totaling ${formatDurationMs(layout.totalMeanMs)}: ${summaryParts.join(", ")}`;
  }, [layout]);

  function handleTogglePin(bucket: PhaseWaitBucketId): void {
    setPinnedBucket((current) => (current === bucket ? null : bucket));
  }

  return (
    <div className={styles["container"]}>
      {scopeBannerText !== null ? (
        <p className={styles["scopeBanner"]} data-testid="phase-wait-scope">
          {scopeBannerText}
        </p>
      ) : null}

      {layout.attributionStatus === "incomplete" ? (
        <div data-testid="phase-wait-incomplete-attribution">
          <StateNotice
            kind="empty"
            title="Additive phase-wait attribution unavailable"
            description="Phase telemetry in this scope includes unresolved or incomplete rework sub-attribution, so the 8-bucket additive breakdown is hidden to prevent double-counting."
          />
        </div>
      ) : (
        <>
          {layout.totalMeanMs <= 0 ? (
            <StateNotice
              kind="empty"
              title="No phase-wait breakdown recorded"
              description={
                excludedUntrackedCount > 0 && mergedPrs !== undefined
                  ? `None of the ${formatCount(mergedPrs)} merged ${mergedPrs === 1 ? "issue" : "issues"} in this scope and time window have reconciled post-claim phase telemetry (pre-telemetry issues are excluded to prevent zero-dilution).`
                  : "No reconciled merged issue lifecycles with positive phase durations exist for this scope and time window."
              }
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
                      onClick={() => handleTogglePin(segment.bucket)}
                    >
                      <title>
                        {`${segment.label}: ${formatDurationMs(segment.meanMs)}/issue (${formatPercent(segment.share)}, total ${formatDurationMs(segment.totalMs)})`}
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

              {/* Keep the expandable inspector below the legend so hovering never shifts buttons under the pointer. */}
              <div
                className={styles["inspector"]}
                aria-live="polite"
                data-testid="phase-wait-inspector"
              >
                {activeEntry !== null ? (
                  <>
                    <div className={styles["inspectorMain"]}>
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
                        <span>{`Total ${formatDurationMs(activeEntry.totalMs)}`}</span>
                        <span>{`p50 ${formatDurationMs(activeEntry.distribution.p50_ms)}`}</span>
                        <span>{`p90 ${formatDurationMs(activeEntry.distribution.p90_ms)}`}</span>
                        <span>{`p95 ${formatDurationMs(activeEntry.distribution.p95_ms)}`}</span>
                        <span>{`n=${activeEntry.distribution.count}`}</span>
                      </div>
                    </div>
                    {activeEntry.bucket ===
                    "first_pass_active_agent_execution" ? (
                      <div className={styles["inspectorDetail"]}>
                        <span className={styles["inspectorDetailLabel"]}>
                          All passes (includes rework): non-additive means per
                          measured merge
                        </span>
                        <div className={styles["inspectorMetrics"]}>
                          <span>{`Copilot LLM ${formatDiagnosticMean(breakdown.copilot_llm_ms)}`}</span>
                          <span>{`Local checks ${formatDiagnosticMean(breakdown.local_checks_ms)}`}</span>
                        </div>
                      </div>
                    ) : null}
                    {activeEntry.bucket === "rework" ? (
                      <div
                        className={styles["inspectorDetail"]}
                        data-testid="phase-wait-rework-subattribution"
                      >
                        <span className={styles["inspectorDetailLabel"]}>
                          Rework sub-attribution (mean / issue):
                        </span>
                        <div className={styles["inspectorMetrics"]}>
                          <span>{`Execution ${formatDurationMs(layout.reworkSubAttribution.execution.mean_ms)}`}</span>
                          <span>{`CI ${formatDurationMs(layout.reworkSubAttribution.ci.mean_ms)}`}</span>
                          <span>{`Review queue ${formatDurationMs(layout.reworkSubAttribution.reviewQueue.mean_ms)}`}</span>
                        </div>
                      </div>
                    ) : null}
                  </>
                ) : (
                  <div className={styles["inspectorMain"]}>
                    <span className={styles["inspectorTitle"]}>
                      Per-issue additive mean across 8 phase buckets
                    </span>
                    <div className={styles["inspectorMetrics"]}>
                      <span>{`Mean ${formatDurationMs(layout.totalMeanMs)}`}</span>
                      <span>{`Total ${formatDurationMs(layout.totalCumulativeMs)}`}</span>
                      <span>Select or hover a phase bucket to inspect</span>
                    </div>
                  </div>
                )}
              </div>
            </div>
          )}

          <DataTable caption="8-bucket wall-clock phase-wait distributions">
            <thead>
              <tr>
                <th scope="col">Phase bucket</th>
                <th scope="col" className={dataTableClasses.numeric}>
                  Mean / issue
                </th>
                <th scope="col" className={dataTableClasses.numeric}>
                  Total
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
                    {formatDurationMs(entry.totalMs)}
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
        </>
      )}
    </div>
  );
}
