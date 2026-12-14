import type { components } from "../api/client";

export type ActiveWorkSummary = components["schemas"]["ActiveWorkSummary"];
export type DurationDistribution =
  components["schemas"]["DurationDistribution"];
export type PhaseBreakdownSummary =
  components["schemas"]["PhaseBreakdownSummary"];
export type PhaseBucket = components["schemas"]["PhaseBucket"];

export type PhaseBreakdownBucketKey =
  | "pre_claim_triage_wait_ms"
  | "pre_claim_backlog_wait_ms"
  | "active_agent_execution_ms"
  | "remote_ci_wait_ms"
  | "peer_review_queue_wait_ms"
  | "human_wait_ms"
  | "unattributed_gap_ms";

export interface PhaseWaitBucketSpec {
  readonly bucket: PhaseBucket;
  readonly key: PhaseBreakdownBucketKey;
  readonly label: string;
  readonly shortLabel: string;
}

/**
 * The 7 additive wall-clock phase buckets per ADR 0007 / ADR 0008.
 * `rework_ms` is intentionally excluded here because it is orthogonal to the
 * 7-bucket decomposition and must never be double-counted in the stacked bar.
 */
export const PHASE_WAIT_BUCKETS: ReadonlyArray<PhaseWaitBucketSpec> = [
  {
    bucket: "pre_claim_triage_wait",
    key: "pre_claim_triage_wait_ms",
    label: "Pre-claim triage wait",
    shortLabel: "Triage wait",
  },
  {
    bucket: "pre_claim_backlog_wait",
    key: "pre_claim_backlog_wait_ms",
    label: "Pre-claim backlog wait",
    shortLabel: "Backlog wait",
  },
  {
    bucket: "active_agent_execution",
    key: "active_agent_execution_ms",
    label: "Active agent execution",
    shortLabel: "Agent execution",
  },
  {
    bucket: "remote_ci_wait",
    key: "remote_ci_wait_ms",
    label: "Remote CI wait",
    shortLabel: "CI wait",
  },
  {
    bucket: "peer_review_queue_wait",
    key: "peer_review_queue_wait_ms",
    label: "Peer review queue wait",
    shortLabel: "Review queue",
  },
  {
    bucket: "human_wait",
    key: "human_wait_ms",
    label: "Human wait",
    shortLabel: "Human wait",
  },
  {
    bucket: "unattributed_gap",
    key: "unattributed_gap_ms",
    label: "Unattributed gap",
    shortLabel: "Unattributed",
  },
];

export interface PhaseWaitBucketEntry {
  readonly bucket: PhaseBucket;
  readonly key: PhaseBreakdownBucketKey;
  readonly label: string;
  readonly shortLabel: string;
  readonly meanMs: number;
  readonly totalMs: number | null;
  readonly share: number;
  readonly distribution: DurationDistribution;
}

export interface PhaseWaitSegment extends PhaseWaitBucketEntry {
  readonly x: number;
  readonly width: number;
}

export interface PhaseWaitBarLayoutOptions {
  readonly viewBoxWidth?: number;
  readonly viewBoxHeight?: number;
  readonly barHeight?: number;
  readonly minSegmentWidth?: number;
}

export interface PhaseWaitBarLayout {
  readonly viewBoxWidth: number;
  readonly viewBoxHeight: number;
  readonly barY: number;
  readonly barHeight: number;
  readonly totalMeanMs: number;
  readonly totalCumulativeMs: number;
  readonly sampledCount: number;
  readonly buckets: ReadonlyArray<PhaseWaitBucketEntry>;
  readonly segments: ReadonlyArray<PhaseWaitSegment>;
}

export const DEFAULT_PHASE_BAR_VIEWBOX_WIDTH = 640;
export const DEFAULT_PHASE_BAR_VIEWBOX_HEIGHT = 36;
export const DEFAULT_PHASE_BAR_HEIGHT = 24;
export const DEFAULT_PHASE_BAR_MIN_SEGMENT_WIDTH = 8;

function sanitizeMeanMs(value: number | null | undefined): number {
  if (
    value === null ||
    value === undefined ||
    !Number.isFinite(value) ||
    value <= 0
  ) {
    return 0;
  }
  return value;
}

/**
 * Recovers cumulative duration (`round(mean_ms * count)`) for a sampled
 * duration distribution, returning `null` when no samples exist.
 */
export function computeDistributionTotalMs(
  distribution: DurationDistribution,
): number | null {
  if (
    !Number.isFinite(distribution.count) ||
    distribution.count <= 0 ||
    distribution.mean_ms === null ||
    distribution.mean_ms === undefined ||
    !Number.isFinite(distribution.mean_ms) ||
    distribution.mean_ms < 0
  ) {
    return null;
  }
  return Math.round(distribution.mean_ms * distribution.count);
}

/**
 * Pure-math layout for the 7-bucket stacked phase-wait SVG bar.
 * Allocates horizontal widths from additive `mean_ms` proportions while
 * clamping very small positive buckets to `minSegmentWidth` without overlapping
 * adjacent segments or overflowing `viewBoxWidth`.
 */
export function computePhaseWaitBarLayout(
  breakdown: PhaseBreakdownSummary,
  options: PhaseWaitBarLayoutOptions = {},
): PhaseWaitBarLayout {
  const viewBoxWidth = Math.max(
    1,
    options.viewBoxWidth ?? DEFAULT_PHASE_BAR_VIEWBOX_WIDTH,
  );
  const viewBoxHeight = Math.max(
    1,
    options.viewBoxHeight ?? DEFAULT_PHASE_BAR_VIEWBOX_HEIGHT,
  );
  const barHeight = Math.min(
    viewBoxHeight,
    Math.max(1, options.barHeight ?? DEFAULT_PHASE_BAR_HEIGHT),
  );
  const barY = (viewBoxHeight - barHeight) / 2;
  const requestedMinWidth = Math.max(
    0,
    options.minSegmentWidth ?? DEFAULT_PHASE_BAR_MIN_SEGMENT_WIDTH,
  );

  const rawMeans = PHASE_WAIT_BUCKETS.map((spec) => {
    const distribution = breakdown[spec.key];
    return {
      spec,
      distribution,
      meanMs: sanitizeMeanMs(distribution.mean_ms),
      totalMs: computeDistributionTotalMs(distribution),
    };
  });

  const totalMeanMs = rawMeans.reduce((sum, item) => sum + item.meanMs, 0);
  const totalCumulativeMs = rawMeans.reduce(
    (sum, item) => sum + (item.totalMs ?? 0),
    0,
  );
  const sampledCount = rawMeans.reduce(
    (max, item) =>
      Number.isFinite(item.distribution.count) && item.distribution.count > max
        ? item.distribution.count
        : max,
    0,
  );

  const buckets: PhaseWaitBucketEntry[] = rawMeans.map((item) => ({
    bucket: item.spec.bucket,
    key: item.spec.key,
    label: item.spec.label,
    shortLabel: item.spec.shortLabel,
    meanMs: item.meanMs,
    totalMs: item.totalMs,
    share: totalMeanMs > 0 ? item.meanMs / totalMeanMs : 0,
    distribution: item.distribution,
  }));

  if (totalMeanMs <= 0) {
    return {
      viewBoxWidth,
      viewBoxHeight,
      barY,
      barHeight,
      totalMeanMs: 0,
      totalCumulativeMs: 0,
      sampledCount,
      buckets,
      segments: [],
    };
  }

  const positiveBuckets = buckets.filter((entry) => entry.meanMs > 0);
  if (positiveBuckets.length === 1) {
    const single = positiveBuckets[0]!;
    return {
      viewBoxWidth,
      viewBoxHeight,
      barY,
      barHeight,
      totalMeanMs,
      totalCumulativeMs,
      sampledCount,
      buckets,
      segments: [{ ...single, x: 0, width: viewBoxWidth }],
    };
  }

  const effectiveMinWidth = Math.min(
    requestedMinWidth,
    viewBoxWidth / positiveBuckets.length,
  );

  // Iteratively lock segments whose proportional share would fall below
  // `effectiveMinWidth`, then distribute remaining width across unlocked ones.
  const lockedWidths = new Map<PhaseBucket, number>();
  let unlocked = positiveBuckets.slice();
  let remainingWidth = viewBoxWidth;

  while (unlocked.length > 0) {
    const unlockedMeanSum = unlocked.reduce(
      (sum, entry) => sum + entry.meanMs,
      0,
    );
    let lockedAny = false;
    const nextUnlocked: PhaseWaitBucketEntry[] = [];

    for (const entry of unlocked) {
      const proportionalWidth =
        unlockedMeanSum > 0
          ? (entry.meanMs / unlockedMeanSum) * remainingWidth
          : 0;
      if (proportionalWidth < effectiveMinWidth) {
        lockedWidths.set(entry.bucket, effectiveMinWidth);
        remainingWidth = Math.max(0, remainingWidth - effectiveMinWidth);
        lockedAny = true;
      } else {
        nextUnlocked.push(entry);
      }
    }

    unlocked = nextUnlocked;
    if (!lockedAny) {
      break;
    }
  }

  const unlockedMeanSum = unlocked.reduce(
    (sum, entry) => sum + entry.meanMs,
    0,
  );

  const segments: PhaseWaitSegment[] = [];
  let cursorX = 0;

  for (let i = 0; i < positiveBuckets.length; i += 1) {
    const entry = positiveBuckets[i]!;
    const isLast = i === positiveBuckets.length - 1;
    let width: number;

    if (isLast) {
      width = Math.max(0, viewBoxWidth - cursorX);
    } else {
      const locked = lockedWidths.get(entry.bucket);
      if (locked !== undefined) {
        width = locked;
      } else {
        width =
          unlockedMeanSum > 0
            ? (entry.meanMs / unlockedMeanSum) * remainingWidth
            : 0;
      }
    }

    segments.push({
      ...entry,
      x: cursorX,
      width,
    });
    cursorX += width;
  }

  return {
    viewBoxWidth,
    viewBoxHeight,
    barY,
    barHeight,
    totalMeanMs,
    totalCumulativeMs,
    sampledCount,
    buckets,
    segments,
  };
}
