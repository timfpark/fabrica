import { useMemo, useState } from "react";
import type { KeyboardEvent } from "react";
import { cx } from "../lib/cx";
import { formatCompactUtc, formatDurationMs } from "../lib/format";
import { computeSparklineLayout } from "./sparklineGeometry";
import type { SparklineInputSample } from "./sparklineGeometry";
import styles from "./TrendSparkline.module.css";

export type SparklineTone = "pr" | "main" | "neutral";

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
  const [focusedIndex, setFocusedIndex] = useState<number | null>(null);

  if (
    layout.points.length === 0 &&
    (focusedIndex !== null || hoveredIndex !== null)
  ) {
    setFocusedIndex(null);
    setHoveredIndex(null);
  }

  const lastIndex = layout.points.length - 1;
  const clampedFocusedIndex =
    focusedIndex !== null && lastIndex >= 0
      ? Math.min(focusedIndex, lastIndex)
      : null;
  const clampedHoveredIndex =
    hoveredIndex !== null && lastIndex >= 0
      ? Math.min(hoveredIndex, lastIndex)
      : null;

  const activeIndex = clampedHoveredIndex ?? clampedFocusedIndex;
  const activePoint =
    activeIndex !== null ? (layout.points[activeIndex] ?? null) : null;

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

  const seriesBadgeToneClass =
    tone === "main"
      ? styles["seriesBadgeMain"]
      : tone === "neutral"
        ? styles["seriesBadgeNeutral"]
        : styles["seriesBadgePr"];

  if (layout.points.length === 0) {
    return (
      <div className={styles["container"]}>
        <div className={styles["row"]}>
          {seriesLabel !== undefined ? (
            <span className={cx(styles["seriesBadge"], seriesBadgeToneClass)}>
              {seriesLabel}
            </span>
          ) : null}
          <span className={styles["empty"]} title={ariaLabel}>
            No samples
          </span>
        </div>
      </div>
    );
  }

  function handleControlFocus(): void {
    setHoveredIndex(null);
    setFocusedIndex((current) =>
      current !== null ? Math.min(current, lastIndex) : lastIndex,
    );
  }

  function handleControlClick(): void {
    setHoveredIndex(null);
    setFocusedIndex((current) =>
      current !== null ? Math.min(current, lastIndex) : lastIndex,
    );
  }

  function handleControlBlur(): void {
    setFocusedIndex(null);
  }

  function handleControlKeyDown(event: KeyboardEvent<HTMLButtonElement>): void {
    switch (event.key) {
      case "ArrowLeft":
      case "ArrowDown": {
        event.preventDefault();
        setHoveredIndex(null);
        setFocusedIndex((current) => {
          if (current === null) {
            return lastIndex;
          }
          return Math.max(0, Math.min(current, lastIndex) - 1);
        });
        break;
      }
      case "ArrowRight":
      case "ArrowUp": {
        event.preventDefault();
        setHoveredIndex(null);
        setFocusedIndex((current) => {
          if (current === null) {
            return 0;
          }
          return Math.min(lastIndex, Math.min(current, lastIndex) + 1);
        });
        break;
      }
      case "Home": {
        event.preventDefault();
        setHoveredIndex(null);
        setFocusedIndex(0);
        break;
      }
      case "End": {
        event.preventDefault();
        setHoveredIndex(null);
        setFocusedIndex(lastIndex);
        break;
      }
      case "Escape": {
        event.preventDefault();
        setHoveredIndex(null);
        setFocusedIndex(null);
        break;
      }
      default:
        break;
    }
  }

  const lineToneClass =
    tone === "main"
      ? styles["toneMain"]
      : tone === "neutral"
        ? styles["toneNeutral"]
        : styles["tonePr"];
  const pointFillClass =
    tone === "main"
      ? styles["pointMain"]
      : tone === "neutral"
        ? styles["pointNeutral"]
        : styles["pointPr"];
  const controlAriaLabel =
    layout.points.length > 1
      ? clampedFocusedIndex !== null
        ? `Inspect ${label} samples (${clampedFocusedIndex + 1}/${layout.points.length}, use Left and Right arrow keys)`
        : `Inspect ${label} samples (use Left and Right arrow keys)`
      : clampedFocusedIndex !== null
        ? `Inspect ${label} sample (1/1)`
        : `Inspect ${label} sample`;
  const controlKeyShortcuts =
    layout.points.length > 1
      ? "ArrowLeft ArrowRight Home End Escape"
      : "Escape";
  const controlText =
    clampedFocusedIndex !== null
      ? layout.points.length > 1
        ? `‹ ${clampedFocusedIndex + 1}/${layout.points.length} ›`
        : "1/1"
      : "Inspect";

  return (
    <div className={styles["container"]}>
      <div className={styles["row"]}>
        {seriesLabel !== undefined ? (
          <span className={cx(styles["seriesBadge"], seriesBadgeToneClass)}>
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
              className={cx(styles["line"], lineToneClass)}
            />
          ) : null}

          {layout.points.map((point) => {
            const isActive = activeIndex === point.index;
            const isLatest = point.index === lastIndex;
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

        <button
          type="button"
          className={cx(
            styles["sampleControl"],
            clampedFocusedIndex !== null && styles["sampleControlActive"],
          )}
          aria-label={controlAriaLabel}
          aria-keyshortcuts={controlKeyShortcuts}
          onFocus={handleControlFocus}
          onBlur={handleControlBlur}
          onClick={handleControlClick}
          onKeyDown={handleControlKeyDown}
        >
          {controlText}
        </button>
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
