import type { components } from "../api/client";

export type DurationDistribution =
  components["schemas"]["DurationDistribution"];
export type PhaseBreakdownSummary =
  components["schemas"]["PhaseBreakdownSummary"];
export type PhaseBucket = components["schemas"]["PhaseBucket"];

export interface PhaseSpanBucketSpec {
  readonly bucket: PhaseBucket;
  readonly label: string;
  readonly shortLabel: string;
}

/**
 * The 7 raw wall-clock phase-span buckets used by individual issue Gantt
 * timelines (`PhaseSpan.bucket`).
 */
export const PHASE_SPAN_BUCKETS: ReadonlyArray<PhaseSpanBucketSpec> = [
  {
    bucket: "pre_claim_triage_wait",
    label: "Pre-claim triage wait",
    shortLabel: "Triage wait",
  },
  {
    bucket: "pre_claim_backlog_wait",
    label: "Pre-claim backlog wait",
    shortLabel: "Backlog wait",
  },
  {
    bucket: "active_agent_execution",
    label: "Active agent execution",
    shortLabel: "Agent execution",
  },
  {
    bucket: "remote_ci_wait",
    label: "Remote CI wait",
    shortLabel: "CI wait",
  },
  {
    bucket: "peer_review_queue_wait",
    label: "Peer review queue wait",
    shortLabel: "Review queue",
  },
  {
    bucket: "human_wait",
    label: "Human wait",
    shortLabel: "Human wait",
  },
  {
    bucket: "unattributed_gap",
    label: "Unattributed gap",
    shortLabel: "Unattributed",
  },
];

export type PhaseWaitBucketId =
  | "pre_claim_triage_wait"
  | "pre_claim_backlog_wait"
  | "first_pass_active_agent_execution"
  | "first_pass_remote_ci_wait"
  | "first_pass_peer_review_queue_wait"
  | "rework"
  | "human_wait"
  | "unattributed_gap";

export type PhaseBreakdownBucketKey =
  | "pre_claim_triage_wait_ms"
  | "pre_claim_backlog_wait_ms"
  | "first_pass_active_agent_execution_ms"
  | "first_pass_remote_ci_wait_ms"
  | "first_pass_peer_review_queue_wait_ms"
  | "rework_ms"
  | "human_wait_ms"
  | "unattributed_gap_ms";

export interface PhaseWaitBucketSpec {
  readonly bucket: PhaseWaitBucketId;
  readonly key: PhaseBreakdownBucketKey;
  readonly fallbackKey?:
    | "active_agent_execution_ms"
    | "remote_ci_wait_ms"
    | "peer_review_queue_wait_ms";
  readonly label: string;
  readonly shortLabel: string;
}

/**
 * The 8 strictly additive Option A wall-clock phase buckets per ADR 0018 §3.3.
 * Splits backward-loop `Rework` cleanly out of first-pass Execution, CI Wait,
 * and Review Queue so all 8 bucket means sum to 100% of sampled Lead Time
 * with zero double-counting.
 */
export const PHASE_WAIT_BUCKETS: ReadonlyArray<PhaseWaitBucketSpec> = [
  {
    bucket: "pre_claim_triage_wait",
    key: "pre_claim_triage_wait_ms",
    label: "Pre-claim Triage",
    shortLabel: "Pre-claim Triage",
  },
  {
    bucket: "pre_claim_backlog_wait",
    key: "pre_claim_backlog_wait_ms",
    label: "Pre-claim Backlog",
    shortLabel: "Pre-claim Backlog",
  },
  {
    bucket: "first_pass_active_agent_execution",
    key: "first_pass_active_agent_execution_ms",
    fallbackKey: "active_agent_execution_ms",
    label: "First-pass Execution",
    shortLabel: "First-pass Execution",
  },
  {
    bucket: "first_pass_remote_ci_wait",
    key: "first_pass_remote_ci_wait_ms",
    fallbackKey: "remote_ci_wait_ms",
    label: "First-pass CI Wait",
    shortLabel: "First-pass CI Wait",
  },
  {
    bucket: "first_pass_peer_review_queue_wait",
    key: "first_pass_peer_review_queue_wait_ms",
    fallbackKey: "peer_review_queue_wait_ms",
    label: "First-pass Review Queue",
    shortLabel: "First-pass Review Queue",
  },
  {
    bucket: "rework",
    key: "rework_ms",
    label: "Rework",
    shortLabel: "Rework",
  },
  {
    bucket: "human_wait",
    key: "human_wait_ms",
    label: "Human Wait",
    shortLabel: "Human Wait",
  },
  {
    bucket: "unattributed_gap",
    key: "unattributed_gap_ms",
    label: "Unattributed Gap",
    shortLabel: "Unattributed Gap",
  },
];

export interface ReworkSubAttribution {
  readonly execution: DurationDistribution;
  readonly ci: DurationDistribution;
  readonly reviewQueue: DurationDistribution;
}

export interface PhaseWaitBucketEntry {
  readonly bucket: PhaseWaitBucketId;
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

export type PhaseWaitAttributionStatus = "ready" | "empty" | "incomplete";

export interface PhaseWaitBarLayout {
  readonly viewBoxWidth: number;
  readonly viewBoxHeight: number;
  readonly barY: number;
  readonly barHeight: number;
  readonly attributionStatus: PhaseWaitAttributionStatus;
  readonly totalMeanMs: number;
  readonly totalCumulativeMs: number;
  readonly sampledCount: number;
  readonly buckets: ReadonlyArray<PhaseWaitBucketEntry>;
  readonly segments: ReadonlyArray<PhaseWaitSegment>;
  readonly reworkSubAttribution: ReworkSubAttribution;
}

export const DEFAULT_PHASE_BAR_VIEWBOX_WIDTH = 640;
export const DEFAULT_PHASE_BAR_VIEWBOX_HEIGHT = 36;
export const DEFAULT_PHASE_BAR_HEIGHT = 24;
export const DEFAULT_PHASE_BAR_MIN_SEGMENT_WIDTH = 8;

const EMPTY_DISTRIBUTION: DurationDistribution = {
  count: 0,
  mean_ms: null,
  p50_ms: null,
  p90_ms: null,
  p95_ms: null,
};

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

function meansReconcile(actual: number, expected: number): boolean {
  const tolerance = Math.max(
    1e-3,
    Math.max(Math.abs(actual), Math.abs(expected)) * 1e-6,
  );
  return Math.abs(actual - expected) <= tolerance;
}

function totalsReconcile(actual: number, expected: number): boolean {
  const tolerance = Math.max(
    2,
    Math.max(Math.abs(actual), Math.abs(expected)) * 1e-6,
  );
  return Math.abs(actual - expected) <= tolerance;
}

function resolveBucketDistribution(
  breakdown: PhaseBreakdownSummary,
  spec: PhaseWaitBucketSpec,
  hasPositiveRework: boolean,
): DurationDistribution {
  const direct = breakdown[spec.key];
  if (direct !== undefined) {
    return direct;
  }
  if (spec.fallbackKey !== undefined && !hasPositiveRework) {
    return breakdown[spec.fallbackKey];
  }
  return EMPTY_DISTRIBUTION;
}

function isOptionAAttributionReconciled(
  breakdown: PhaseBreakdownSummary,
  hasPositiveRework: boolean,
): boolean {
  const hasAllFirstPassFields =
    breakdown.first_pass_active_agent_execution_ms !== undefined &&
    breakdown.first_pass_remote_ci_wait_ms !== undefined &&
    breakdown.first_pass_peer_review_queue_wait_ms !== undefined;
  const hasAllReworkSubFields =
    breakdown.rework_active_agent_execution_ms !== undefined &&
    breakdown.rework_remote_ci_wait_ms !== undefined &&
    breakdown.rework_peer_review_queue_wait_ms !== undefined;

  if (hasPositiveRework && (!hasAllFirstPassFields || !hasAllReworkSubFields)) {
    return false;
  }

  const reworkMean = sanitizeMeanMs(breakdown.rework_ms.mean_ms);
  const reworkTotal = computeDistributionTotalMs(breakdown.rework_ms) ?? 0;

  const rwExecDist =
    breakdown.rework_active_agent_execution_ms ?? EMPTY_DISTRIBUTION;
  const rwCiDist = breakdown.rework_remote_ci_wait_ms ?? EMPTY_DISTRIBUTION;
  const rwReviewDist =
    breakdown.rework_peer_review_queue_wait_ms ?? EMPTY_DISTRIBUTION;

  const rwExecMean = sanitizeMeanMs(rwExecDist.mean_ms);
  const rwCiMean = sanitizeMeanMs(rwCiDist.mean_ms);
  const rwReviewMean = sanitizeMeanMs(rwReviewDist.mean_ms);

  if (!meansReconcile(rwExecMean + rwCiMean + rwReviewMean, reworkMean)) {
    return false;
  }

  const rwSubTotal =
    (computeDistributionTotalMs(rwExecDist) ?? 0) +
    (computeDistributionTotalMs(rwCiDist) ?? 0) +
    (computeDistributionTotalMs(rwReviewDist) ?? 0);
  if (!totalsReconcile(rwSubTotal, reworkTotal)) {
    return false;
  }

  const splitPairs: ReadonlyArray<{
    readonly raw: DurationDistribution;
    readonly firstPass: DurationDistribution;
    readonly reworkSub: DurationDistribution;
  }> = [
    {
      raw: breakdown.active_agent_execution_ms,
      firstPass:
        breakdown.first_pass_active_agent_execution_ms ??
        (hasPositiveRework
          ? EMPTY_DISTRIBUTION
          : breakdown.active_agent_execution_ms),
      reworkSub: rwExecDist,
    },
    {
      raw: breakdown.remote_ci_wait_ms,
      firstPass:
        breakdown.first_pass_remote_ci_wait_ms ??
        (hasPositiveRework ? EMPTY_DISTRIBUTION : breakdown.remote_ci_wait_ms),
      reworkSub: rwCiDist,
    },
    {
      raw: breakdown.peer_review_queue_wait_ms,
      firstPass:
        breakdown.first_pass_peer_review_queue_wait_ms ??
        (hasPositiveRework
          ? EMPTY_DISTRIBUTION
          : breakdown.peer_review_queue_wait_ms),
      reworkSub: rwReviewDist,
    },
  ];

  for (const pair of splitPairs) {
    const rawMean = sanitizeMeanMs(pair.raw.mean_ms);
    const fpMean = sanitizeMeanMs(pair.firstPass.mean_ms);
    const rwMean = sanitizeMeanMs(pair.reworkSub.mean_ms);
    if (!meansReconcile(fpMean + rwMean, rawMean)) {
      return false;
    }

    const rawTotal = computeDistributionTotalMs(pair.raw) ?? 0;
    const fpTotal = computeDistributionTotalMs(pair.firstPass) ?? 0;
    const rwTotal = computeDistributionTotalMs(pair.reworkSub) ?? 0;
    if (!totalsReconcile(fpTotal + rwTotal, rawTotal)) {
      return false;
    }
  }

  return true;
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
 * Pure-math layout for the Option A 8-bucket stacked phase-wait SVG bar.
 * Validates that first-pass and rework sub-attribution distributions reconcile
 * against the raw phase totals before allocating horizontal widths, returning
 * `attributionStatus: "incomplete"` when historical or partial telemetry cannot
 * be decomposed additively without double-counting.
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

  const hasPositiveRework = sanitizeMeanMs(breakdown.rework_ms.mean_ms) > 0;
  const reworkSubAttribution: ReworkSubAttribution = {
    execution: breakdown.rework_active_agent_execution_ms ?? EMPTY_DISTRIBUTION,
    ci: breakdown.rework_remote_ci_wait_ms ?? EMPTY_DISTRIBUTION,
    reviewQueue:
      breakdown.rework_peer_review_queue_wait_ms ?? EMPTY_DISTRIBUTION,
  };

  const rawDistributions: ReadonlyArray<DurationDistribution> = [
    breakdown.pre_claim_triage_wait_ms,
    breakdown.pre_claim_backlog_wait_ms,
    breakdown.active_agent_execution_ms,
    breakdown.remote_ci_wait_ms,
    breakdown.peer_review_queue_wait_ms,
    breakdown.human_wait_ms,
    breakdown.unattributed_gap_ms,
    breakdown.rework_ms,
  ];

  const rawSampledCount = rawDistributions.reduce(
    (max, distribution) =>
      Number.isFinite(distribution.count) && distribution.count > max
        ? distribution.count
        : max,
    0,
  );

  if (!isOptionAAttributionReconciled(breakdown, hasPositiveRework)) {
    const emptyBuckets: PhaseWaitBucketEntry[] = PHASE_WAIT_BUCKETS.map(
      (spec) => ({
        bucket: spec.bucket,
        key: spec.key,
        label: spec.label,
        shortLabel: spec.shortLabel,
        meanMs: 0,
        totalMs: null,
        share: 0,
        distribution: EMPTY_DISTRIBUTION,
      }),
    );

    return {
      viewBoxWidth,
      viewBoxHeight,
      barY,
      barHeight,
      attributionStatus: "incomplete",
      totalMeanMs: 0,
      totalCumulativeMs: 0,
      sampledCount: rawSampledCount,
      buckets: emptyBuckets,
      segments: [],
      reworkSubAttribution,
    };
  }

  const rawMeans = PHASE_WAIT_BUCKETS.map((spec) => {
    const distribution = resolveBucketDistribution(
      breakdown,
      spec,
      hasPositiveRework,
    );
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
    rawSampledCount,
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
      attributionStatus: "empty",
      totalMeanMs: 0,
      totalCumulativeMs: 0,
      sampledCount,
      buckets,
      segments: [],
      reworkSubAttribution,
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
      attributionStatus: "ready",
      totalMeanMs,
      totalCumulativeMs,
      sampledCount,
      buckets,
      segments: [{ ...single, x: 0, width: viewBoxWidth }],
      reworkSubAttribution,
    };
  }

  const effectiveMinWidth = Math.min(
    requestedMinWidth,
    viewBoxWidth / positiveBuckets.length,
  );

  // Iteratively lock segments whose proportional share would fall below
  // `effectiveMinWidth`, then distribute remaining width across unlocked ones.
  const lockedWidths = new Map<PhaseWaitBucketId, number>();
  let unlocked = positiveBuckets.slice();
  let remainingWidth = viewBoxWidth;

  while (unlocked.length > 0) {
    const unlockedMeanSum = unlocked.reduce(
      (sum, entry) => sum + entry.meanMs,
      0,
    );
    const passWidth = remainingWidth;
    let newlyLockedCount = 0;
    const nextUnlocked: PhaseWaitBucketEntry[] = [];

    for (const entry of unlocked) {
      const proportionalWidth =
        unlockedMeanSum > 0 ? (entry.meanMs / unlockedMeanSum) * passWidth : 0;
      if (proportionalWidth < effectiveMinWidth) {
        lockedWidths.set(entry.bucket, effectiveMinWidth);
        newlyLockedCount += 1;
      } else {
        nextUnlocked.push(entry);
      }
    }

    unlocked = nextUnlocked;
    if (newlyLockedCount === 0) {
      break;
    }
    remainingWidth = Math.max(
      0,
      remainingWidth - newlyLockedCount * effectiveMinWidth,
    );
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
    attributionStatus: "ready",
    totalMeanMs,
    totalCumulativeMs,
    sampledCount,
    buckets,
    segments,
    reworkSubAttribution,
  };
}
