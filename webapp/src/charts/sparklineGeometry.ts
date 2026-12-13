export type SparklineSampleStatus = "ok" | "fail" | "neutral";

export interface SparklineInputSample {
  readonly ts: string;
  readonly duration_ms: number;
  readonly status?: SparklineSampleStatus;
  readonly detail?: string;
}

export interface SparklinePoint {
  readonly index: number;
  readonly x: number;
  readonly y: number;
  readonly ts: string;
  readonly durationMs: number;
  readonly status: SparklineSampleStatus;
  readonly detail: string | null;
}

export interface SparklineLayoutOptions {
  readonly viewBoxWidth?: number;
  readonly viewBoxHeight?: number;
  readonly paddingX?: number;
  readonly paddingY?: number;
  /**
   * Telemetry baseline endpoints sort `recent_samples` newest-first.
   * Leave false (default) to reverse them into chronological left-to-right order.
   */
  readonly alreadyChronological?: boolean;
}

export interface SparklineLayout {
  readonly viewBoxWidth: number;
  readonly viewBoxHeight: number;
  readonly baselineY: number;
  readonly points: ReadonlyArray<SparklinePoint>;
  readonly pathD: string;
  readonly minMs: number | null;
  readonly maxMs: number | null;
  readonly earliestMs: number | null;
  readonly latestMs: number | null;
  readonly isFlat: boolean;
}

export const DEFAULT_SPARKLINE_VIEWBOX_WIDTH = 144;
export const DEFAULT_SPARKLINE_VIEWBOX_HEIGHT = 32;
export const DEFAULT_SPARKLINE_PADDING_X = 4;
export const DEFAULT_SPARKLINE_PADDING_Y = 4;

function roundCoord(value: number): number {
  return Math.round(value * 100) / 100;
}

/**
 * Pure-math layout for declarative SVG baseline trend sparklines.
 * Reverses newest-first API samples chronologically and handles 0-sample,
 * 1-sample, and flat-duration edge cases without division by zero.
 */
export function computeSparklineLayout(
  samples: ReadonlyArray<SparklineInputSample>,
  options: SparklineLayoutOptions = {},
): SparklineLayout {
  const viewBoxWidth = Math.max(
    1,
    options.viewBoxWidth ?? DEFAULT_SPARKLINE_VIEWBOX_WIDTH,
  );
  const viewBoxHeight = Math.max(
    1,
    options.viewBoxHeight ?? DEFAULT_SPARKLINE_VIEWBOX_HEIGHT,
  );
  const paddingX = Math.min(
    viewBoxWidth / 2,
    Math.max(0, options.paddingX ?? DEFAULT_SPARKLINE_PADDING_X),
  );
  const paddingY = Math.min(
    viewBoxHeight / 2,
    Math.max(0, options.paddingY ?? DEFAULT_SPARKLINE_PADDING_Y),
  );
  const innerWidth = Math.max(0, viewBoxWidth - paddingX * 2);
  const innerHeight = Math.max(0, viewBoxHeight - paddingY * 2);
  const midY = roundCoord(paddingY + innerHeight / 2);

  const valid = samples.filter(
    (sample) => Number.isFinite(sample.duration_ms) && sample.duration_ms >= 0,
  );

  if (valid.length === 0) {
    return {
      viewBoxWidth,
      viewBoxHeight,
      baselineY: midY,
      points: [],
      pathD: "",
      minMs: null,
      maxMs: null,
      earliestMs: null,
      latestMs: null,
      isFlat: false,
    };
  }

  const ordered = options.alreadyChronological
    ? valid.slice()
    : valid.slice().reverse();

  let minMs = ordered[0]!.duration_ms;
  let maxMs = ordered[0]!.duration_ms;
  for (const sample of ordered) {
    if (sample.duration_ms < minMs) {
      minMs = sample.duration_ms;
    }
    if (sample.duration_ms > maxMs) {
      maxMs = sample.duration_ms;
    }
  }

  const earliestMs = ordered[0]!.duration_ms;
  const latestMs = ordered[ordered.length - 1]!.duration_ms;
  const span = maxMs - minMs;
  const isFlat = span === 0;

  if (ordered.length === 1) {
    const only = ordered[0]!;
    const point: SparklinePoint = {
      index: 0,
      x: roundCoord(paddingX + innerWidth / 2),
      y: midY,
      ts: only.ts,
      durationMs: only.duration_ms,
      status: only.status ?? "neutral",
      detail: only.detail ?? null,
    };
    return {
      viewBoxWidth,
      viewBoxHeight,
      baselineY: midY,
      points: [point],
      pathD: "",
      minMs,
      maxMs,
      earliestMs,
      latestMs,
      isFlat: true,
    };
  }

  const count = ordered.length;
  const points: SparklinePoint[] = ordered.map((sample, index) => {
    const x = roundCoord(paddingX + (index / (count - 1)) * innerWidth);
    const y = isFlat
      ? midY
      : roundCoord(
          paddingY +
            innerHeight -
            ((sample.duration_ms - minMs) / span) * innerHeight,
        );
    return {
      index,
      x,
      y,
      ts: sample.ts,
      durationMs: sample.duration_ms,
      status: sample.status ?? "neutral",
      detail: sample.detail ?? null,
    };
  });

  const pathD = points
    .map((point, index) => `${index === 0 ? "M" : "L"} ${point.x} ${point.y}`)
    .join(" ");

  return {
    viewBoxWidth,
    viewBoxHeight,
    baselineY: isFlat ? midY : roundCoord(paddingY + innerHeight),
    points,
    pathD,
    minMs,
    maxMs,
    earliestMs,
    latestMs,
    isFlat,
  };
}
