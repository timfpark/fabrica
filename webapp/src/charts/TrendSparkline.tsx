import { useMemo, useState } from "react";
import { cx } from "../lib/cx";
import { formatCompactUtc, formatDurationMs } from "../lib/format";
import { computeSparklineLayout } from "./sparklineGeometry";
import type { SparklineInputSample } from "./sparklineGeometry";
import styles from "./TrendSparkline.module.css";

export type SparklineTone = "pr" | "main";

export interface TrendSparklineProps {
  readonly samples: ReadonlyArray<SparklineInputSample>;
  readonly label: string;
  readonly tone?: SparklineTone;
  readonly seriesLabel?: string;
  readonly alreadyChronological?: boolean;
}

export function TrendSparkline({
  samples,
  label,
  tone = "pr",
  seriesLabel,
  alreadyChronological = false,
}: TrendSparklineProps) {
  const layout = useMemo(
    () =>
      computeSparklineLayout(samples, {
        alreadyChronological,
      }),
    [samples, alreadyChronological],
  );

  const [hoveredIndex, setHoveredIndex] = useState<number | null>(null);

  const activePoint =
    hoveredIndex !== null ? (layout.points[hoveredIndex] ?? null) : null;

  const ariaLabel = useMemo(() => {
    if (layout.points.length === 0) {
      return `${label}: no samples recorded`;
    }
    if (layout.points.length === 1) {
      return `${label}: 1 sample at ${formatDurationMs(layout.latestMs)}`;
    }
    if (layout.isFlat) {
      return `${label}: ${layout.points.length} samples, flat at ${formatDurationMs(layout.latestMs)}`;
    }
    return `${label}: ${layout.points.length} samples chronologically from ${formatDurationMs(layout.earliestMs)} to ${formatDurationMs(layout.latestMs)} (min ${formatDurationMs(layout.minMs)}, max ${formatDurationMs(layout.maxMs)})`;
  }, [label, layout]);

  if (layout.points.length === 0) {
    return (
      <div className={styles["container"]}>
        <div className={styles["row"]}>
          {seriesLabel !== undefined ? (
            <span
              className={cx(
                styles["seriesBadge"],
                tone === "main"
                  ? styles["seriesBadgeMain"]
                  : styles["seriesBadgePr"],
              )}
            >
              {seriesLabel}
            </span>
          ) : null}
          <span className={styles["empty"]} aria-label={ariaLabel}>
            No samples
          </span>
        </div>
      </div>
    );
  }

  const pointFillClass =
    tone === "main" ? styles["pointMain"] : styles["pointPr"];

  return (
    <div className={styles["container"]}>
      <div className={styles["row"]}>
        {seriesLabel !== undefined ? (
          <span
            className={cx(
              styles["seriesBadge"],
              tone === "main"
                ? styles["seriesBadgeMain"]
                : styles["seriesBadgePr"],
            )}
          >
            {seriesLabel}
          </span>
        ) : null}

        <svg
          className={styles["svg"]}
          viewBox={`0 0 ${layout.viewBoxWidth} ${layout.viewBoxHeight}`}
          role="img"
          aria-label={ariaLabel}
        >
          <line
            x1={0}
            y1={layout.baselineY}
            x2={layout.viewBoxWidth}
            y2={layout.baselineY}
            className={styles["baseline"]}
          />

          {layout.pathD.length > 0 ? (
            <path
              d={layout.pathD}
              className={cx(
                styles["line"],
                tone === "main" ? styles["toneMain"] : styles["tonePr"],
              )}
            />
          ) : null}

          {layout.points.map((point) => {
            const isActive = hoveredIndex === point.index;
            const isLatest = point.index === layout.points.length - 1;
            const radius = isActive
              ? 3.5
              : isLatest || layout.points.length === 1
                ? 2.75
                : 2;
            const detailSuffix =
              point.detail !== null ? ` (${point.detail})` : "";

            return (
              <circle
                key={`${point.index}-${point.ts}`}
                cx={point.x}
                cy={point.y}
                r={radius}
                className={cx(
                  styles["point"],
                  point.status === "fail"
                    ? styles["pointFail"]
                    : pointFillClass,
                  isActive && styles["pointActive"],
                )}
                onMouseEnter={() => setHoveredIndex(point.index)}
                onMouseLeave={() => setHoveredIndex(null)}
              >
                <title>
                  {`${formatCompactUtc(point.ts)}: ${formatDurationMs(point.durationMs)}${detailSuffix}`}
                </title>
              </circle>
            );
          })}
        </svg>
      </div>

      <div className={styles["readout"]} aria-live="polite">
        {activePoint !== null ? (
          <>
            <span className={styles["readoutLatest"]}>
              {formatDurationMs(activePoint.durationMs)}
            </span>
            <span>{formatCompactUtc(activePoint.ts)}</span>
            {activePoint.detail !== null ? (
              <span>{activePoint.detail}</span>
            ) : null}
          </>
        ) : (
          <>
            <span className={styles["readoutLatest"]}>
              {`latest ${formatDurationMs(layout.latestMs)}`}
            </span>
            <span>
              {layout.points.length === 1
                ? "1 sample"
                : layout.isFlat
                  ? `flat · n=${layout.points.length}`
                  : `${formatDurationMs(layout.minMs)}–${formatDurationMs(layout.maxMs)} · n=${layout.points.length}`}
            </span>
          </>
        )}
      </div>
    </div>
  );
}
