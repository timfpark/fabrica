import type { components } from "../api/client";
import type { FilterState } from "../lib/filters";
import { isValidRfc3339 } from "../lib/filters";

export type ThroughputBucketUnit =
  components["schemas"]["ThroughputBucketUnit"];
export type ThroughputBucket = components["schemas"]["ThroughputBucket"];
export type ThroughputSeriesResponse =
  components["schemas"]["ThroughputSeriesResponse"];

export const MAX_THROUGHPUT_BUCKETS = 366;

export const HOUR_BUCKET_DISABLED_TOOLTIP = "Hour view supports up to 15 days";
export const DAY_BUCKET_DISABLED_TOOLTIP = "Day view supports up to 366 days";

export const THROUGHPUT_BUCKET_OPTIONS: ReadonlyArray<{
  readonly value: ThroughputBucketUnit;
  readonly label: string;
}> = [
  { value: "hour", label: "Hour" },
  { value: "day", label: "Day" },
  { value: "week", label: "Week" },
];

const HOUR_MS = 60 * 60 * 1000;
const DAY_MS = 24 * HOUR_MS;
const WEEK_MS = 7 * DAY_MS;

const DEFAULT_HOUR_MAX_SPAN_MS = 48 * HOUR_MS;
const DEFAULT_DAY_MAX_SPAN_MS = 45 * DAY_MS;

export const DEFAULT_THROUGHPUT_VIEWBOX_WIDTH = 720;
export const DEFAULT_THROUGHPUT_VIEWBOX_HEIGHT = 180;
export const DEFAULT_THROUGHPUT_PADDING_TOP = 10;
export const DEFAULT_THROUGHPUT_PADDING_BOTTOM = 4;
const MAX_BAR_WIDTH = 44;

export function parseThroughputBucket(
  raw: string | null | undefined,
): ThroughputBucketUnit | null {
  if (raw === null || raw === undefined) {
    return null;
  }
  const trimmed = raw.trim().toLowerCase();
  if (trimmed === "hour" || trimmed === "day" || trimmed === "week") {
    return trimmed;
  }
  return null;
}

function getBucketStepMs(unit: ThroughputBucketUnit): number {
  if (unit === "hour") {
    return HOUR_MS;
  }
  if (unit === "day") {
    return DAY_MS;
  }
  return WEEK_MS;
}

/**
 * Floors a UTC timestamp in milliseconds to its UTC-aligned bucket boundary:
 * - `hour`: `YYYY-MM-DDTHH:00:00Z`
 * - `day`: `YYYY-MM-DDT00:00:00Z`
 * - `week`: ISO 8601 week starting Monday `00:00:00Z`
 *
 * Matches `fabrica_core::telemetry_api::checked_floor_utc_bucket` exactly.
 */
export function floorUtcBucketMs(
  tsMs: number,
  unit: ThroughputBucketUnit,
): number {
  if (unit === "hour") {
    return Math.floor(tsMs / HOUR_MS) * HOUR_MS;
  }
  if (unit === "day") {
    return Math.floor(tsMs / DAY_MS) * DAY_MS;
  }
  const d = new Date(tsMs);
  const daysSinceMonday = (d.getUTCDay() + 6) % 7;
  const dayStartMs = Date.UTC(
    d.getUTCFullYear(),
    d.getUTCMonth(),
    d.getUTCDate(),
  );
  return dayStartMs - daysSinceMonday * DAY_MS;
}

/**
 * Computes the exact inclusive count of UTC buckets spanning
 * `[floor_utc(from, unit), floor_utc(to, unit)]`, matching server-side
 * `validate_throughput_bucket_count` (`MAX_THROUGHPUT_BUCKETS = 366`).
 */
export function countUtcBuckets(
  fromIso: string,
  toIso: string,
  unit: ThroughputBucketUnit,
): number | null {
  if (!isValidRfc3339(fromIso) || !isValidRfc3339(toIso)) {
    return null;
  }
  const fromMs = Date.parse(fromIso);
  const toMs = Date.parse(toIso);
  if (Number.isNaN(fromMs) || Number.isNaN(toMs) || fromMs > toMs) {
    return null;
  }

  const firstStart = floorUtcBucketMs(fromMs, unit);
  const lastStart = floorUtcBucketMs(toMs, unit);
  const stepMs = getBucketStepMs(unit);
  return Math.floor((lastStart - firstStart) / stepMs) + 1;
}

/**
 * Deterministic default bucket unit per ADR 0018 §3.2:
 * - `24h` -> `hour`
 * - `7d` / `30d` -> `day`
 * - custom `<= 48h` -> `hour`, `<= 45d` -> `day`, `> 45d` -> `week`
 */
export function getDefaultThroughputBucket(
  filters: Pick<FilterState, "window" | "from" | "to">,
): ThroughputBucketUnit {
  if (filters.window === "24h") {
    return "hour";
  }
  if (filters.window === "7d" || filters.window === "30d") {
    return "day";
  }

  if (
    filters.from !== null &&
    filters.to !== null &&
    isValidRfc3339(filters.from) &&
    isValidRfc3339(filters.to)
  ) {
    const spanMs = Date.parse(filters.to) - Date.parse(filters.from);
    if (Number.isFinite(spanMs) && spanMs >= 0) {
      if (spanMs <= DEFAULT_HOUR_MAX_SPAN_MS) {
        return "hour";
      }
      if (spanMs <= DEFAULT_DAY_MAX_SPAN_MS) {
        return "day";
      }
      return "week";
    }
  }

  return "hour";
}

/**
 * Checks whether the requested `unit` stays within `MAX_THROUGHPUT_BUCKETS` (366)
 * for the active filter scope.
 */
export function isThroughputBucketAllowed(
  filters: Pick<FilterState, "window" | "from" | "to">,
  unit: ThroughputBucketUnit,
): boolean {
  if (filters.window === "24h" || filters.window === "7d") {
    return true;
  }
  if (filters.window === "30d") {
    return unit !== "hour";
  }
  if (filters.from !== null && filters.to !== null) {
    const count = countUtcBuckets(filters.from, filters.to, unit);
    if (count !== null) {
      return count <= MAX_THROUGHPUT_BUCKETS;
    }
  }
  return true;
}

export interface ResolvedThroughputBucketState {
  readonly defaultBucket: ThroughputBucketUnit;
  readonly effectiveBucket: ThroughputBucketUnit;
  readonly hourDisabled: boolean;
  readonly dayDisabled: boolean;
  readonly needsUrlClear: boolean;
}

/**
 * Resolves the effective bucket unit from the active window filter and optional
 * `?bucket=` URL parameter, applying the 366-bucket guard and identifying when
 * `?bucket=` should be omitted from the URL.
 */
export function resolveThroughputBucketState(
  filters: Pick<FilterState, "window" | "from" | "to">,
  rawBucketParam: string | null,
): ResolvedThroughputBucketState {
  const defaultBucket = getDefaultThroughputBucket(filters);
  const hourDisabled = !isThroughputBucketAllowed(filters, "hour");
  const dayDisabled = !isThroughputBucketAllowed(filters, "day");
  const requested = parseThroughputBucket(rawBucketParam);

  let effectiveBucket: ThroughputBucketUnit;
  if (requested !== null && isThroughputBucketAllowed(filters, requested)) {
    effectiveBucket = requested;
  } else if (isThroughputBucketAllowed(filters, defaultBucket)) {
    effectiveBucket = defaultBucket;
  } else {
    effectiveBucket = "week";
  }

  const hasRawParam = rawBucketParam !== null && rawBucketParam.length > 0;
  const needsUrlClear =
    hasRawParam &&
    (requested === null ||
      requested === defaultBucket ||
      !isThroughputBucketAllowed(filters, requested));

  return {
    defaultBucket,
    effectiveBucket,
    hourDisabled,
    dayDisabled,
    needsUrlClear,
  };
}

export function formatThroughputRate(
  ratePerBucket: number,
  unit: ThroughputBucketUnit,
): string {
  const safe =
    Number.isFinite(ratePerBucket) && ratePerBucket >= 0 ? ratePerBucket : 0;
  return `${safe.toFixed(1)} PRs / ${unit}`;
}

export function formatWindowScopeBadge(
  filters: Pick<FilterState, "window" | "from" | "to">,
): string {
  if (filters.window === "24h") {
    return "Window · Last 24h";
  }
  if (filters.window === "7d") {
    return "Window · Last 7d";
  }
  if (filters.window === "30d") {
    return "Window · Last 30d";
  }
  return "Window · Custom range";
}

export function formatBucketTickUtc(
  isoTimestamp: string,
  unit: ThroughputBucketUnit,
): string {
  const parsed = Date.parse(isoTimestamp);
  if (Number.isNaN(parsed)) {
    return isoTimestamp;
  }
  const iso = new Date(parsed).toISOString();
  if (unit === "hour") {
    return `${iso.slice(5, 10)} ${iso.slice(11, 16)}Z`;
  }
  return iso.slice(0, 10);
}

export function formatBucketIntervalUtc(
  bucketStart: string,
  bucketEnd: string,
  unit: ThroughputBucketUnit,
): string {
  const startMs = Date.parse(bucketStart);
  const endMs = Date.parse(bucketEnd);
  if (Number.isNaN(startMs) || Number.isNaN(endMs)) {
    return `${bucketStart} – ${bucketEnd}`;
  }
  const startIso = new Date(startMs).toISOString();
  const endIso = new Date(endMs).toISOString();

  if (unit === "hour") {
    const startDay = startIso.slice(0, 10);
    const endDay = endIso.slice(0, 10);
    if (startDay === endDay) {
      return `${startDay} ${startIso.slice(11, 16)}–${endIso.slice(11, 16)} UTC`;
    }
    return `${startDay} ${startIso.slice(11, 16)} – ${endDay} ${endIso.slice(11, 16)} UTC`;
  }

  if (unit === "day") {
    return `${startIso.slice(0, 10)} UTC`;
  }

  return `${startIso.slice(0, 10)} – ${endIso.slice(0, 10)} UTC`;
}

export interface ThroughputGridLine {
  readonly y: number;
  readonly value: number;
}

export interface ThroughputBarGeometry {
  readonly index: number;
  readonly bucket: ThroughputBucket;
  readonly slotX: number;
  readonly slotWidth: number;
  readonly barX: number;
  readonly barWidth: number;
  readonly autonomous: number;
  readonly human: number;
  readonly total: number;
  readonly autonomousY: number;
  readonly autonomousHeight: number;
  readonly humanY: number;
  readonly humanHeight: number;
  readonly intervalLabel: string;
  readonly tickLabel: string;
}

export interface ThroughputAxisTicks {
  readonly start: string | null;
  readonly mid: string | null;
  readonly end: string | null;
}

export interface ThroughputBarLayoutOptions {
  readonly viewBoxWidth?: number;
  readonly viewBoxHeight?: number;
  readonly paddingTop?: number;
  readonly paddingBottom?: number;
}

export interface ThroughputBarLayout {
  readonly viewBoxWidth: number;
  readonly viewBoxHeight: number;
  readonly paddingTop: number;
  readonly paddingBottom: number;
  readonly baselineY: number;
  readonly plotHeight: number;
  readonly maxCount: number;
  readonly yAxisMax: number;
  readonly yAxisMid: number | null;
  readonly gridLines: ReadonlyArray<ThroughputGridLine>;
  readonly bars: ReadonlyArray<ThroughputBarGeometry>;
  readonly xTicks: ThroughputAxisTicks;
}

function sanitizeCount(value: number): number {
  if (!Number.isFinite(value) || value <= 0) {
    return 0;
  }
  return Math.floor(value);
}

/**
 * Pure-math vertical stacked bar chart geometry for `ThroughputBarChart`.
 * Stacks `autonomous_merged_prs` at the bottom and `human_merged_prs` on top,
 * maintaining non-overlapping columns from 1 up to 366 buckets with zero
 * inline styles or SVG text elements.
 */
export function computeThroughputBarLayout(
  buckets: ReadonlyArray<ThroughputBucket>,
  unit: ThroughputBucketUnit,
  options: ThroughputBarLayoutOptions = {},
): ThroughputBarLayout {
  const viewBoxWidth = Math.max(
    1,
    options.viewBoxWidth ?? DEFAULT_THROUGHPUT_VIEWBOX_WIDTH,
  );
  const viewBoxHeight = Math.max(
    1,
    options.viewBoxHeight ?? DEFAULT_THROUGHPUT_VIEWBOX_HEIGHT,
  );
  const paddingTop = Math.max(
    0,
    options.paddingTop ?? DEFAULT_THROUGHPUT_PADDING_TOP,
  );
  const paddingBottom = Math.max(
    0,
    options.paddingBottom ?? DEFAULT_THROUGHPUT_PADDING_BOTTOM,
  );
  const baselineY = Math.max(paddingTop + 1, viewBoxHeight - paddingBottom);
  const plotHeight = Math.max(1, baselineY - paddingTop);

  if (buckets.length === 0) {
    return {
      viewBoxWidth,
      viewBoxHeight,
      paddingTop,
      paddingBottom,
      baselineY,
      plotHeight,
      maxCount: 0,
      yAxisMax: 0,
      yAxisMid: null,
      gridLines: [{ y: baselineY, value: 0 }],
      bars: [],
      xTicks: { start: null, mid: null, end: null },
    };
  }

  const normalized = buckets.map((bucket) => {
    const autonomous = sanitizeCount(bucket.autonomous_merged_prs);
    const human = sanitizeCount(bucket.human_merged_prs);
    const total = Math.max(
      sanitizeCount(bucket.merged_prs),
      autonomous + human,
    );
    return { bucket, autonomous, human, total };
  });

  const maxCount = normalized.reduce(
    (max, item) => (item.total > max ? item.total : max),
    0,
  );
  const yAxisMax = maxCount;
  // Omit the midpoint tick for odd maxima so the 50% grid line and HTML label
  // always represent an exact integer count without inline positioning styles.
  const yAxisMid = yAxisMax >= 2 && yAxisMax % 2 === 0 ? yAxisMax / 2 : null;

  const gridLines: ThroughputGridLine[] = [{ y: paddingTop, value: yAxisMax }];
  if (yAxisMid !== null) {
    gridLines.push({ y: paddingTop + plotHeight / 2, value: yAxisMid });
  }
  gridLines.push({ y: baselineY, value: 0 });

  const count = normalized.length;
  const slotWidth = viewBoxWidth / count;
  const gap = count <= 1 ? 0 : Math.min(6, slotWidth * 0.2);
  const barWidth = Math.max(0.5, Math.min(MAX_BAR_WIDTH, slotWidth - gap));

  const bars: ThroughputBarGeometry[] = normalized.map((item, index) => {
    const slotX = index * slotWidth;
    const barX = slotX + (slotWidth - barWidth) / 2;

    const totalHeight =
      maxCount > 0 && item.total > 0
        ? Math.min(
            plotHeight,
            Math.max(3, (item.total / maxCount) * plotHeight),
          )
        : 0;

    let autonomousHeight = 0;
    let humanHeight = 0;

    if (item.autonomous > 0 && item.human > 0 && totalHeight > 0) {
      const sumParts = item.autonomous + item.human;
      const rawAuto = (item.autonomous / sumParts) * totalHeight;
      const rawHuman = totalHeight - rawAuto;
      const minSegment = Math.min(2, totalHeight / 2);

      if (rawAuto < minSegment) {
        autonomousHeight = minSegment;
        humanHeight = Math.max(0, totalHeight - minSegment);
      } else if (rawHuman < minSegment) {
        humanHeight = minSegment;
        autonomousHeight = Math.max(0, totalHeight - minSegment);
      } else {
        autonomousHeight = rawAuto;
        humanHeight = rawHuman;
      }
    } else if (item.autonomous > 0) {
      autonomousHeight = totalHeight;
    } else if (item.human > 0) {
      humanHeight = totalHeight;
    }

    const autonomousY = baselineY - autonomousHeight;
    const humanY = autonomousY - humanHeight;

    return {
      index,
      bucket: item.bucket,
      slotX,
      slotWidth,
      barX,
      barWidth,
      autonomous: item.autonomous,
      human: item.human,
      total: item.total,
      autonomousY,
      autonomousHeight,
      humanY,
      humanHeight,
      intervalLabel: formatBucketIntervalUtc(
        item.bucket.bucket_start,
        item.bucket.bucket_end,
        unit,
      ),
      tickLabel: formatBucketTickUtc(item.bucket.bucket_start, unit),
    };
  });

  const firstBar = bars[0]!;
  const lastBar = bars[bars.length - 1]!;
  const midBar =
    bars.length >= 3 ? bars[Math.floor((bars.length - 1) / 2)]! : null;

  const xTicks: ThroughputAxisTicks = {
    start: firstBar.tickLabel,
    mid: midBar !== null ? midBar.tickLabel : null,
    end: bars.length >= 2 ? lastBar.tickLabel : null,
  };

  return {
    viewBoxWidth,
    viewBoxHeight,
    paddingTop,
    paddingBottom,
    baselineY,
    plotHeight,
    maxCount,
    yAxisMax,
    yAxisMid,
    gridLines,
    bars,
    xTicks,
  };
}
