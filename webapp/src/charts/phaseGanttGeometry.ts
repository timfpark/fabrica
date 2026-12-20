import type { components } from "../api/client";
import {
  formatCompactUtc,
  formatDurationMs,
  formatStageLabel,
} from "../lib/format";
import { PHASE_SPAN_BUCKETS } from "./phaseWaitGeometry";
import type { PhaseBucket } from "./phaseWaitGeometry";

export type PhaseSpan = components["schemas"]["PhaseSpan"];
export type TimelineEntry = components["schemas"]["TimelineEntry"];
export type LoopCycle = components["schemas"]["WorkflowLoopCycleItem"];

export type HandoffDirection =
  "author_to_reviewer" | "reviewer_to_author" | "agent_handoff";

export interface PhaseGanttHandoff {
  readonly id: string;
  readonly ts: string;
  readonly tsMs: number;
  readonly x: number;
  readonly fromAgent: string;
  readonly toAgent: string;
  readonly event: string;
  readonly stage: string | null;
  readonly direction: HandoffDirection;
  readonly label: string;
  readonly spanIndex: number | null;
}

export interface PhaseGanttBoundaryEvent {
  readonly ts: string;
  readonly source: TimelineEntry["source"];
  readonly event: string;
  readonly actor: string | null;
  readonly stage: string | null;
}

export interface PhaseGanttGapContext {
  readonly prevPhaseLabel: string | null;
  readonly nextPhaseLabel: string | null;
  readonly boundaryEvents: ReadonlyArray<PhaseGanttBoundaryEvent>;
  readonly totalBoundaryEventCount: number;
}

export interface PhaseGanttBar {
  readonly kind: "span";
  readonly id: string;
  readonly index: number;
  readonly bucket: PhaseBucket;
  readonly passKind: components["schemas"]["SpanPassKind"] | null;
  readonly loopId: string | null;
  readonly loopCycle: number | null;
  readonly stage: string | null;
  readonly stageLabel: string | null;
  readonly label: string;
  readonly shortLabel: string;
  readonly startAt: string;
  readonly endAt: string;
  readonly startMs: number;
  readonly endMs: number;
  readonly durationMs: number;
  readonly share: number;
  readonly x: number;
  readonly width: number;
  readonly compressed: boolean;
  readonly isMinorGap: boolean;
  readonly isHumanPause: boolean;
  readonly pauseReasons: ReadonlyArray<string>;
  readonly agents: ReadonlyArray<string>;
  readonly handoffs: ReadonlyArray<PhaseGanttHandoff>;
  readonly gapContext: PhaseGanttGapContext | null;
}

export interface PhaseGanttCycle {
  readonly kind: "cycle";
  readonly id: string;
  readonly passKind: "backward_loop" | "intra_phase_loop";
  readonly loopId: string;
  readonly loopCycle: number;
  readonly startAt: string;
  readonly endAt: string;
  readonly durationMs: number;
  readonly x: number;
  readonly width: number;
  readonly stages: readonly string[];
  readonly agents: readonly string[];
}

export type PhaseGanttSelection = PhaseGanttBar | PhaseGanttCycle;

export interface PhaseGanttTick {
  readonly index: number;
  readonly tsMs: number;
  readonly x: number;
  readonly label: string;
}

export interface PhaseGanttLayoutOptions {
  readonly loopCycles?: readonly LoopCycle[];
  readonly viewBoxWidth?: number;
  readonly viewBoxHeight?: number;
  readonly barHeight?: number;
  readonly minSpanWidth?: number;
  readonly tickCount?: number;
  readonly hideMinorUnattributedGaps?: boolean;
}

export interface PhaseSpanVisibilitySummary {
  readonly totalCount: number;
  readonly minorGapCount: number;
  readonly minorGapDurationMs: number;
}

export interface PhaseGanttLayout {
  readonly viewBoxWidth: number;
  readonly viewBoxHeight: number;
  readonly barY: number;
  readonly barHeight: number;
  readonly domainStartMs: number | null;
  readonly domainEndMs: number | null;
  readonly totalWallClockMs: number;
  readonly totalSpanDurationMs: number;
  readonly totalSpanCount: number;
  readonly minorGapCount: number;
  readonly minorGapDurationMs: number;
  readonly hiddenMinorGapCount: number;
  readonly hiddenMinorGapDurationMs: number;
  readonly humanPauseCount: number;
  readonly humanPauseDurationMs: number;
  readonly hasDynamicRangeCompression: boolean;
  readonly presentBuckets: ReadonlyArray<{
    readonly bucket: PhaseBucket;
    readonly label: string;
    readonly shortLabel: string;
    readonly totalDurationMs: number;
    readonly count: number;
  }>;
  readonly bars: ReadonlyArray<PhaseGanttBar>;
  readonly cycles: readonly PhaseGanttCycle[];
  readonly handoffs: ReadonlyArray<PhaseGanttHandoff>;
  readonly ticks: ReadonlyArray<PhaseGanttTick>;
}

export const DEFAULT_GANTT_VIEWBOX_WIDTH = 800;
export const DEFAULT_GANTT_VIEWBOX_HEIGHT = 96;
export const DEFAULT_GANTT_BAR_HEIGHT = 30;
export const DEFAULT_GANTT_MIN_SPAN_WIDTH = 12;
export const DEFAULT_GANTT_TICK_COUNT = 5;

/**
 * Presentation threshold below which `unattributed_gap` spans are hidden by
 * default in `PhaseGanttTimeline` while remaining counted in exact backend and
 * legend totals.
 */
export const MINOR_UNATTRIBUTED_GAP_THRESHOLD_MS = 60_000;

export function isMinorUnattributedGap(
  bucket: PhaseBucket,
  durationMs: number,
): boolean {
  return (
    bucket === "unattributed_gap" &&
    durationMs < MINOR_UNATTRIBUTED_GAP_THRESHOLD_MS
  );
}

/**
 * Thresholds governing minimum-width expansion for `unattributed_gap` spans.
 * Sub-second gaps (< 1s) and short negligible gaps (< 10s AND < 1% of total
 * wall-clock duration) stay proportional so tiny slivers never bloat the Gantt
 * chart; meaningful gaps (>= 10s or >= 1% of wall-clock) remain expanded for
 * clickability.
 */
export const UNATTRIBUTED_GAP_SUBSECOND_MS = 1_000;
export const UNATTRIBUTED_GAP_MEANINGFUL_DURATION_MS = 10_000;
export const UNATTRIBUTED_GAP_MEANINGFUL_SHARE = 0.01;

export const DEFAULT_GAP_BOUNDARY_WINDOW_MS = 1_000;
export const DEFAULT_GAP_BOUNDARY_EVENT_LIMIT = 5;

const BUCKET_META_MAP: ReadonlyMap<
  PhaseBucket,
  { readonly label: string; readonly shortLabel: string }
> = new Map(
  PHASE_SPAN_BUCKETS.map((spec) => [
    spec.bucket,
    { label: spec.label, shortLabel: spec.shortLabel },
  ]),
);

const HUMAN_PAUSE_LABELS = new Set(["needs-clarification", "needs-human"]);

interface NormalizedSpan {
  readonly originalIndex: number;
  readonly bucket: PhaseBucket;
  readonly stage: string | null;
  readonly startAt: string;
  readonly endAt: string;
  readonly startMs: number;
  readonly endMs: number;
  readonly durationMs: number;
}

interface ParsedEntry {
  readonly entry: TimelineEntry;
  readonly tsMs: number;
  readonly originalIndex: number;
}

interface RawSlot {
  readonly kind: "span" | "gap";
  readonly spanIndex: number | null;
  readonly startMs: number;
  readonly endMs: number;
  readonly durationMs: number;
}

interface LaidOutSlot extends RawSlot {
  readonly x: number;
  readonly width: number;
  readonly compressed: boolean;
}

function getBucketMeta(bucket: PhaseBucket): {
  readonly label: string;
  readonly shortLabel: string;
} {
  return (
    BUCKET_META_MAP.get(bucket) ?? {
      label: bucket.replace(/_/g, " "),
      shortLabel: bucket.replace(/_/g, " "),
    }
  );
}

function formatPhaseSpanLabel(span: NormalizedSpan): string {
  const meta = getBucketMeta(span.bucket);
  if (span.stage === null) {
    return meta.label;
  }
  return `${meta.label} (${formatStageLabel(span.stage)})`;
}

function isHeartbeatEntry(entry: TimelineEntry): boolean {
  return entry.event.trim().toLowerCase() === "runner.heartbeat";
}

function buildGapContext(
  spanIndex: number,
  spans: ReadonlyArray<NormalizedSpan>,
  entries: ReadonlyArray<ParsedEntry>,
): PhaseGanttGapContext {
  const span = spans[spanIndex]!;
  const prevSpan = spanIndex > 0 ? spans[spanIndex - 1]! : null;
  const nextSpan = spanIndex + 1 < spans.length ? spans[spanIndex + 1]! : null;

  const windowStart = span.startMs - DEFAULT_GAP_BOUNDARY_WINDOW_MS;
  const windowEnd = span.endMs + DEFAULT_GAP_BOUNDARY_WINDOW_MS;
  const matched: PhaseGanttBoundaryEvent[] = [];

  for (const { entry, tsMs } of entries) {
    if (tsMs < windowStart) {
      continue;
    }
    if (tsMs > windowEnd) {
      break;
    }
    if (isHeartbeatEntry(entry)) {
      continue;
    }
    const rawActor = entry.agent_or_actor?.trim() ?? "";
    const rawStage = entry.stage?.trim() ?? "";
    matched.push({
      ts: entry.ts,
      source: entry.source,
      event: entry.event,
      actor: rawActor.length > 0 ? rawActor : null,
      stage: rawStage.length > 0 ? rawStage : null,
    });
  }

  return {
    prevPhaseLabel: prevSpan !== null ? formatPhaseSpanLabel(prevSpan) : null,
    nextPhaseLabel: nextSpan !== null ? formatPhaseSpanLabel(nextSpan) : null,
    boundaryEvents: matched.slice(0, DEFAULT_GAP_BOUNDARY_EVENT_LIMIT),
    totalBoundaryEventCount: matched.length,
  };
}

function isExpandableSpan(
  span: NormalizedSpan,
  totalRawDuration: number,
): boolean {
  if (span.bucket !== "unattributed_gap") {
    return true;
  }
  if (span.durationMs < UNATTRIBUTED_GAP_SUBSECOND_MS) {
    return false;
  }
  if (span.durationMs >= UNATTRIBUTED_GAP_MEANINGFUL_DURATION_MS) {
    return true;
  }
  const share = totalRawDuration > 0 ? span.durationMs / totalRawDuration : 0;
  return share >= UNATTRIBUTED_GAP_MEANINGFUL_SHARE;
}

function parseSortedEntries(
  entries: ReadonlyArray<TimelineEntry>,
): ReadonlyArray<ParsedEntry> {
  const parsed: ParsedEntry[] = [];
  for (let i = 0; i < entries.length; i += 1) {
    const entry = entries[i]!;
    const tsMs = Date.parse(entry.ts);
    if (!Number.isNaN(tsMs)) {
      parsed.push({ entry, tsMs, originalIndex: i });
    }
  }
  parsed.sort((a, b) => {
    if (a.tsMs !== b.tsMs) {
      return a.tsMs - b.tsMs;
    }
    return a.originalIndex - b.originalIndex;
  });
  return parsed;
}

function extractLabelsFromDetails(details: unknown): ReadonlyArray<string> {
  if (
    details === null ||
    typeof details !== "object" ||
    Array.isArray(details)
  ) {
    return [];
  }
  const labels: string[] = [];

  for (const [key, val] of Object.entries(details)) {
    if (
      (key === "label_name" || key === "label") &&
      typeof val === "string" &&
      val.trim().length > 0
    ) {
      labels.push(val.trim().toLowerCase());
    } else if (key === "labels" && Array.isArray(val)) {
      for (const item of val) {
        if (typeof item === "string" && item.trim().length > 0) {
          labels.push(item.trim().toLowerCase());
        }
      }
    }
  }

  return labels;
}

function isReviewEntry(entry: TimelineEntry): boolean {
  if (entry.stage === "review") {
    return true;
  }
  const lowerEvent = entry.event.toLowerCase();
  return lowerEvent.startsWith("review.");
}

function detectPauseReasons(
  span: NormalizedSpan,
  entries: ReadonlyArray<ParsedEntry>,
): ReadonlyArray<string> {
  if (span.bucket === "pre_claim_triage_wait") {
    return ["needs-triage"];
  }
  if (span.bucket !== "human_wait") {
    return [];
  }

  const reasons = new Set<string>();
  const toleranceMs = 1_000;
  const windowStart = span.startMs - toleranceMs;
  const windowEnd = span.endMs + toleranceMs;

  // Track human-wait labels that are active across the span window.
  const openLabels = new Set<string>();

  for (const { entry, tsMs } of entries) {
    const lowerEvent = entry.event.toLowerCase();
    const labels = extractLabelsFromDetails(entry.details);

    if (lowerEvent === "labeled") {
      for (const label of labels) {
        if (HUMAN_PAUSE_LABELS.has(label)) {
          if (tsMs <= windowEnd) {
            openLabels.add(label);
            if (tsMs >= windowStart) {
              reasons.add(label);
            }
          }
        }
      }
    } else if (lowerEvent === "unlabeled") {
      for (const label of labels) {
        if (HUMAN_PAUSE_LABELS.has(label)) {
          if (tsMs >= windowStart && tsMs <= windowEnd) {
            reasons.add(label);
          }
          if (tsMs < windowStart) {
            openLabels.delete(label);
          }
        }
      }
    }

    if (
      tsMs >= windowStart &&
      tsMs <= windowEnd &&
      (lowerEvent === "pr.handoff_human_merge" ||
        lowerEvent.includes("handoff_human_merge"))
    ) {
      reasons.add("pr.handoff_human_merge");
    }
  }

  for (const label of openLabels) {
    reasons.add(label);
  }

  if (reasons.size === 0) {
    return ["human_wait"];
  }
  return Array.from(reasons);
}

function collectSpanAgents(
  span: Pick<NormalizedSpan, "startMs" | "endMs">,
  entries: ReadonlyArray<ParsedEntry>,
): ReadonlyArray<string> {
  const agents: string[] = [];
  const seen = new Set<string>();
  const toleranceMs = 1_000;
  const windowStart = span.startMs - toleranceMs;
  const windowEnd = span.endMs + toleranceMs;

  for (const { entry, tsMs } of entries) {
    if (entry.source !== "runner") {
      continue;
    }
    if (tsMs < windowStart || tsMs > windowEnd) {
      continue;
    }
    const actor = entry.agent_or_actor?.trim() ?? "";
    if (actor.length > 0 && !seen.has(actor)) {
      seen.add(actor);
      agents.push(actor);
    }
  }
  return agents;
}

function projectTimestampToX(
  tsMs: number,
  domainStartMs: number,
  domainEndMs: number,
  slots: ReadonlyArray<LaidOutSlot>,
  viewBoxWidth: number,
): number {
  if (slots.length === 0 || domainEndMs <= domainStartMs) {
    return viewBoxWidth / 2;
  }
  if (tsMs <= domainStartMs) {
    return 0;
  }
  if (tsMs >= domainEndMs) {
    return viewBoxWidth;
  }

  for (const slot of slots) {
    if (tsMs < slot.startMs) {
      return slot.x;
    }
    if (tsMs <= slot.endMs) {
      const spanRange = slot.endMs - slot.startMs;
      if (spanRange <= 0) {
        return slot.x + slot.width / 2;
      }
      const ratio = (tsMs - slot.startMs) / spanRange;
      return slot.x + ratio * slot.width;
    }
  }

  return viewBoxWidth;
}

function findContainingSpanIndex(
  tsMs: number,
  spans: ReadonlyArray<NormalizedSpan>,
): number | null {
  if (spans.length === 0) {
    return null;
  }

  for (let i = 0; i < spans.length; i += 1) {
    const span = spans[i]!;
    if (tsMs >= span.startMs && tsMs <= span.endMs) {
      return i;
    }
  }

  // Fallback to nearest span by midpoint distance.
  let bestIndex = 0;
  let bestDistance = Number.POSITIVE_INFINITY;
  for (let i = 0; i < spans.length; i += 1) {
    const span = spans[i]!;
    const dist =
      tsMs < span.startMs
        ? span.startMs - tsMs
        : Math.max(0, tsMs - span.endMs);
    if (dist < bestDistance) {
      bestDistance = dist;
      bestIndex = i;
    }
  }
  return bestIndex;
}

function formatTickLabel(
  tsMs: number,
  domainStartMs: number,
  totalWallClockMs: number,
  isBoundary: boolean,
): string {
  if (isBoundary || totalWallClockMs <= 0) {
    return formatCompactUtc(new Date(tsMs).toISOString());
  }
  const offsetMs = Math.max(0, tsMs - domainStartMs);
  return `+${formatDurationMs(offsetMs)}`;
}

function normalizePhaseSpans(
  phaseSpans: ReadonlyArray<PhaseSpan>,
): ReadonlyArray<NormalizedSpan> {
  const normalizedSpans: NormalizedSpan[] = [];
  for (let i = 0; i < phaseSpans.length; i += 1) {
    const span = phaseSpans[i]!;
    const startMs = Date.parse(span.start_at);
    const parsedEndMs = Date.parse(span.end_at);
    if (Number.isNaN(startMs) || Number.isNaN(parsedEndMs)) {
      continue;
    }
    const endMs = Math.max(startMs, parsedEndMs);
    const durationMs =
      Number.isFinite(span.duration_ms) && span.duration_ms >= 0
        ? span.duration_ms
        : Math.max(0, endMs - startMs);

    const rawStage = span.stage?.trim() ?? "";
    const stage = rawStage.length > 0 ? rawStage : null;

    normalizedSpans.push({
      originalIndex: i,
      bucket: span.bucket,
      stage,
      startAt: span.start_at,
      endAt: span.end_at,
      startMs,
      endMs,
      durationMs,
    });
  }

  normalizedSpans.sort((a, b) => {
    if (a.startMs !== b.startMs) {
      return a.startMs - b.startMs;
    }
    if (a.endMs !== b.endMs) {
      return a.endMs - b.endMs;
    }
    return a.originalIndex - b.originalIndex;
  });

  return normalizedSpans;
}

/**
 * Summarizes valid phase spans and `< 1m` minor `unattributed_gap` counts using
 * the same normalization rules as `computePhaseGanttLayout`.
 */
export function summarizePhaseSpans(
  phaseSpans: ReadonlyArray<PhaseSpan>,
): PhaseSpanVisibilitySummary {
  const normalizedSpans = normalizePhaseSpans(phaseSpans);
  let minorGapCount = 0;
  let minorGapDurationMs = 0;
  for (const span of normalizedSpans) {
    if (isMinorUnattributedGap(span.bucket, span.durationMs)) {
      minorGapCount += 1;
      minorGapDurationMs += span.durationMs;
    }
  }
  return {
    totalCount: normalizedSpans.length,
    minorGapCount,
    minorGapDurationMs,
  };
}

function computeLaidOutSlots(
  spans: ReadonlyArray<NormalizedSpan>,
  viewBoxWidth: number,
  requestedMinSpanWidth: number,
  hideMinorUnattributedGaps: boolean,
): ReadonlyArray<LaidOutSlot> {
  if (spans.length === 0) {
    return [];
  }

  if (spans.length === 1) {
    const only = spans[0]!;
    return [
      {
        kind: "span",
        spanIndex: 0,
        startMs: only.startMs,
        endMs: only.endMs,
        durationMs: only.durationMs,
        x: 0,
        width: viewBoxWidth,
        compressed: false,
      },
    ];
  }

  const rawSlots: RawSlot[] = [];
  for (let i = 0; i < spans.length; i += 1) {
    const span = spans[i]!;
    if (i > 0) {
      const prev = spans[i - 1]!;
      if (span.startMs > prev.endMs) {
        rawSlots.push({
          kind: "gap",
          spanIndex: null,
          startMs: prev.endMs,
          endMs: span.startMs,
          durationMs: span.startMs - prev.endMs,
        });
      }
    }
    rawSlots.push({
      kind: "span",
      spanIndex: i,
      startMs: span.startMs,
      endMs: span.endMs,
      durationMs: Math.max(0, span.endMs - span.startMs),
    });
  }

  const totalRawDuration = rawSlots.reduce(
    (sum, slot) => sum + slot.durationMs,
    0,
  );

  // If all spans are zero-duration at the exact same timestamp, distribute
  // evenly across visible spans (or all spans if none are visible).
  if (totalRawDuration <= 0) {
    const visibleIndices = new Set<number>();
    for (let i = 0; i < spans.length; i += 1) {
      const span = spans[i]!;
      if (
        !hideMinorUnattributedGaps ||
        !isMinorUnattributedGap(span.bucket, span.durationMs)
      ) {
        visibleIndices.add(i);
      }
    }
    const distributeCount =
      visibleIndices.size > 0 ? visibleIndices.size : spans.length;
    const equalWidth = viewBoxWidth / distributeCount;
    let cursorX = 0;
    let distributedSoFar = 0;

    return spans.map((span, idx) => {
      const receivesWidth =
        visibleIndices.size === 0 || visibleIndices.has(idx);
      let width = 0;
      if (receivesWidth) {
        distributedSoFar += 1;
        width =
          distributedSoFar === distributeCount
            ? Math.max(0, viewBoxWidth - cursorX)
            : equalWidth;
      }
      const x = cursorX;
      cursorX += width;
      return {
        kind: "span" as const,
        spanIndex: idx,
        startMs: span.startMs,
        endMs: span.endMs,
        durationMs: span.durationMs,
        x,
        width,
        compressed: false,
      };
    });
  }

  const expandableSlotIndices = new Set<number>();
  for (let i = 0; i < rawSlots.length; i += 1) {
    const slot = rawSlots[i]!;
    if (slot.kind === "span" && slot.spanIndex !== null) {
      const span = spans[slot.spanIndex]!;
      const isHiddenMinorGap =
        hideMinorUnattributedGaps &&
        isMinorUnattributedGap(span.bucket, span.durationMs);
      if (!isHiddenMinorGap && isExpandableSpan(span, totalRawDuration)) {
        expandableSlotIndices.add(i);
      }
    }
  }

  const effectiveMinWidth =
    expandableSlotIndices.size > 0
      ? Math.min(
          requestedMinSpanWidth,
          viewBoxWidth / expandableSlotIndices.size,
        )
      : 0;

  // Iteratively lock expandable span slots whose proportional width falls below
  // `effectiveMinWidth`, then distribute remaining width across unlocked slots.
  // Negligible `unattributed_gap` spans remain unlocked so they render at their
  // honest proportional width instead of visually bloating the chart.
  const lockedIndices = new Map<number, number>();
  let unlockedIndices = rawSlots.map((_, idx) => idx);
  let remainingWidth = viewBoxWidth;

  while (unlockedIndices.length > 0) {
    const unlockedDuration = unlockedIndices.reduce(
      (sum, idx) => sum + rawSlots[idx]!.durationMs,
      0,
    );
    const passWidth = remainingWidth;
    let newlyLockedCount = 0;
    const nextUnlocked: number[] = [];

    for (const idx of unlockedIndices) {
      const slot = rawSlots[idx]!;
      if (!expandableSlotIndices.has(idx)) {
        nextUnlocked.push(idx);
        continue;
      }

      const proportionalWidth =
        unlockedDuration > 0
          ? (slot.durationMs / unlockedDuration) * passWidth
          : 0;

      if (proportionalWidth < effectiveMinWidth) {
        lockedIndices.set(idx, effectiveMinWidth);
        newlyLockedCount += 1;
      } else {
        nextUnlocked.push(idx);
      }
    }

    unlockedIndices = nextUnlocked;
    if (newlyLockedCount === 0) {
      break;
    }
    remainingWidth = Math.max(
      0,
      remainingWidth - newlyLockedCount * effectiveMinWidth,
    );
  }

  const unlockedDuration = unlockedIndices.reduce(
    (sum, idx) => sum + rawSlots[idx]!.durationMs,
    0,
  );

  // If all remaining unlocked slots have 0 duration (e.g. only 0ms gaps),
  // redistribute any leftover width equally across locked spans.
  const extraPerSpan =
    unlockedDuration <= 0 && remainingWidth > 0 && lockedIndices.size > 0
      ? remainingWidth / lockedIndices.size
      : 0;

  const laidOut: LaidOutSlot[] = [];
  let cursorX = 0;

  for (let i = 0; i < rawSlots.length; i += 1) {
    const slot = rawSlots[i]!;
    const isLast = i === rawSlots.length - 1;
    let width: number;
    let compressed = false;

    const lockedWidth = lockedIndices.get(i);
    if (lockedWidth !== undefined) {
      width = lockedWidth + extraPerSpan;
      const rawProportional =
        (slot.durationMs / totalRawDuration) * viewBoxWidth;
      compressed = rawProportional < effectiveMinWidth - 1e-6;
    } else if (unlockedDuration > 0) {
      width = (slot.durationMs / unlockedDuration) * remainingWidth;
    } else {
      width = 0;
    }

    if (isLast) {
      width = Math.max(0, viewBoxWidth - cursorX);
    }

    laidOut.push({
      ...slot,
      x: cursorX,
      width,
      compressed,
    });
    cursorX += width;
  }

  return laidOut;
}

function cycleKey(loopId: string, cycle: number): string {
  return `cycle-${loopId}-${cycle}`;
}

function recordedCycleTiming(record: LoopCycle | undefined) {
  if (
    record &&
    Date.parse(record.started_at) <= Date.parse(record.ended_at) &&
    Number.isFinite(record.wall_clock_ms) &&
    record.wall_clock_ms >= 0
  ) {
    return {
      startAt: record.started_at,
      endAt: record.ended_at,
      durationMs: record.wall_clock_ms,
    };
  }
  return null;
}

function fitCycleTrack(
  track: PhaseGanttCycle[],
  viewBoxWidth: number,
  requestedMinSpanWidth: number,
): PhaseGanttCycle[] {
  if (track.length === 0) return [];
  const minWidth = Math.min(
    Math.max(1, requestedMinSpanWidth),
    viewBoxWidth / track.length,
  );
  let cursor = 0;
  return track
    .sort((a, b) => a.x - b.x)
    .map((cycle, index) => {
      // Center short controls on their projection, reserving room for later
      // controls even when several retries land at the very end of the chart.
      const limit = viewBoxWidth - (track.length - index - 1) * minWidth;
      const preferredX = cycle.x - Math.max(0, minWidth - cycle.width) / 2;
      const x = Math.max(cursor, Math.min(preferredX, limit - minWidth));
      const width = Math.min(
        limit - x,
        Math.max(minWidth, cycle.x + cycle.width - x),
      );
      cursor = x + width;
      return { ...cycle, x, width };
    });
}

function localRetryStage(
  bars: readonly PhaseGanttBar[],
  startMs: number,
  endMs: number,
): string | null {
  let best: { stage: string; startMs: number; overlapMs: number } | null = null;
  for (const bar of bars) {
    if (bar.bucket !== "active_agent_execution" || bar.stage === null) continue;

    const overlapMs =
      Math.min(endMs, bar.endMs) - Math.max(startMs, bar.startMs);
    if (startMs === endMs) {
      if (startMs < bar.startMs || startMs >= bar.endMs) continue;
    } else if (overlapMs <= 0) {
      continue;
    }

    if (
      best === null ||
      overlapMs > best.overlapMs ||
      (overlapMs === best.overlapMs &&
        (bar.startMs < best.startMs ||
          (bar.startMs === best.startMs && bar.stage < best.stage)))
    ) {
      best = { stage: bar.stage, startMs: bar.startMs, overlapMs };
    }
  }
  return best?.stage ?? null;
}

function layoutCycles(
  bars: readonly PhaseGanttBar[],
  records: ReadonlyMap<string, LoopCycle>,
  entries: readonly ParsedEntry[],
  project: (ms: number) => number,
  domainStartMs: number,
  domainEndMs: number,
  viewBoxWidth: number,
  requestedMinSpanWidth: number,
): PhaseGanttCycle[] {
  const groups = new Map<
    string,
    Pick<
      PhaseGanttCycle,
      "loopId" | "loopCycle" | "passKind" | "startAt" | "endAt"
    > & {
      members: PhaseGanttBar[];
    }
  >();

  // A local retry nested inside a backward loop has a cycle record but no
  // separate phase span: the wall-clock partition gives the backward loop priority.
  for (const [id, record] of records) {
    groups.set(id, {
      loopId: record.loop_id,
      loopCycle: record.cycle_number,
      passKind:
        record.loop_kind === "backward" ? "backward_loop" : "intra_phase_loop",
      startAt: record.started_at,
      endAt: record.ended_at,
      members: [],
    });
  }
  for (const bar of bars) {
    if (
      (bar.passKind !== "backward_loop" &&
        bar.passKind !== "intra_phase_loop") ||
      bar.loopId === null ||
      bar.loopCycle === null
    ) {
      continue;
    }
    const key = cycleKey(bar.loopId, bar.loopCycle);
    const group = groups.get(key);
    if (group) {
      group.members.push(bar);
    } else {
      groups.set(key, {
        loopId: bar.loopId,
        loopCycle: bar.loopCycle,
        passKind: bar.passKind,
        startAt: bar.startAt,
        endAt: bar.endAt,
        members: [bar],
      });
    }
  }

  const tracks: Record<PhaseGanttCycle["passKind"], PhaseGanttCycle[]> = {
    backward_loop: [],
    intra_phase_loop: [],
  };
  for (const [id, group] of groups) {
    const { members, loopId, loopCycle, passKind } = group;
    const record = records.get(id);
    const first = members[0];
    const last = members.at(-1);
    const startAt = first?.startAt ?? group.startAt;
    const endAt = last?.endAt ?? group.endAt;
    const startMs = Date.parse(startAt);
    const endMs = Date.parse(endAt);
    if (
      !Number.isFinite(startMs) ||
      !Number.isFinite(endMs) ||
      endMs < startMs ||
      endMs < domainStartMs ||
      startMs > domainEndMs
    ) {
      continue;
    }
    const x = first?.x ?? project(startMs);
    const right = last ? last.x + last.width : project(endMs);

    const stages = new Set<string>();
    const agents = new Set<string>();
    for (const bar of members) {
      if (bar.stage !== null) stages.add(bar.stage);
      for (const agent of bar.agents) agents.add(agent);
    }
    // Nested retries return to the local_checks gate, not a runner stage.
    if (members.length === 0 && loopId === "local_check_retry") {
      const stage = localRetryStage(bars, startMs, endMs);
      if (stage !== null) stages.add(stage);
    }
    if (stages.size === 0 && record?.return_node) {
      stages.add(record.return_node);
    }
    if (members.length === 0) {
      for (const agent of collectSpanAgents({ startMs, endMs }, entries)) {
        agents.add(agent);
      }
      if (record?.agent) agents.add(record.agent);
    }
    tracks[passKind].push({
      kind: "cycle",
      id,
      passKind,
      loopId,
      loopCycle,
      // Visible members position the control but may omit gaps at either end.
      ...(recordedCycleTiming(record) ?? {
        startAt,
        endAt,
        durationMs: endMs - startMs,
      }),
      x,
      width: right - x,
      stages: [...stages],
      agents: [...agents],
    });
  }
  return Object.values(tracks)
    .flatMap((track) =>
      fitCycleTrack(track, viewBoxWidth, requestedMinSpanWidth),
    )
    .sort((a, b) => a.x - b.x);
}

/**
 * Pure-math layout for the horizontal wall-clock SVG Gantt phase-span timeline.
 * Enforces a minimum visible/focusable bar width under extreme dynamic ranges
 * (e.g. seconds-long CI runs next to multi-day human pauses) without overlapping
 * bars or overflowing `viewBoxWidth`, while projecting multi-agent handoff
 * markers and time-axis ticks onto the exact piecewise-linear timeline.
 */
export function computePhaseGanttLayout(
  phaseSpans: ReadonlyArray<PhaseSpan>,
  entries: ReadonlyArray<TimelineEntry> = [],
  options: PhaseGanttLayoutOptions = {},
): PhaseGanttLayout {
  const viewBoxWidth = Math.max(
    1,
    options.viewBoxWidth ?? DEFAULT_GANTT_VIEWBOX_WIDTH,
  );
  const viewBoxHeight = Math.max(
    1,
    options.viewBoxHeight ?? DEFAULT_GANTT_VIEWBOX_HEIGHT,
  );
  const barHeight = Math.min(
    viewBoxHeight,
    Math.max(1, options.barHeight ?? DEFAULT_GANTT_BAR_HEIGHT),
  );
  const barY = Math.round((viewBoxHeight - barHeight) / 2);
  const requestedMinSpanWidth = Math.max(
    0,
    options.minSpanWidth ?? DEFAULT_GANTT_MIN_SPAN_WIDTH,
  );
  const tickCount = Math.max(2, options.tickCount ?? DEFAULT_GANTT_TICK_COUNT);
  const hideMinorUnattributedGaps = options.hideMinorUnattributedGaps ?? false;

  const normalizedSpans = normalizePhaseSpans(phaseSpans);

  if (normalizedSpans.length === 0) {
    return {
      viewBoxWidth,
      viewBoxHeight,
      barY,
      barHeight,
      domainStartMs: null,
      domainEndMs: null,
      totalWallClockMs: 0,
      totalSpanDurationMs: 0,
      totalSpanCount: 0,
      minorGapCount: 0,
      minorGapDurationMs: 0,
      hiddenMinorGapCount: 0,
      hiddenMinorGapDurationMs: 0,
      humanPauseCount: 0,
      humanPauseDurationMs: 0,
      hasDynamicRangeCompression: false,
      presentBuckets: [],
      bars: [],
      cycles: [],
      handoffs: [],
      ticks: [],
    };
  }

  const domainStartMs = normalizedSpans[0]!.startMs;
  const domainEndMs = normalizedSpans.reduce(
    (maxEnd, span) => Math.max(maxEnd, span.endMs),
    domainStartMs,
  );
  const totalWallClockMs = Math.max(0, domainEndMs - domainStartMs);
  const totalSpanDurationMs = normalizedSpans.reduce(
    (sum, span) => sum + span.durationMs,
    0,
  );

  const sortedEntries = parseSortedEntries(entries);
  const laidOutSlots = computeLaidOutSlots(
    normalizedSpans,
    viewBoxWidth,
    requestedMinSpanWidth,
    hideMinorUnattributedGaps,
  );
  const project = (ms: number) =>
    projectTimestampToX(
      ms,
      domainStartMs,
      domainEndMs,
      laidOutSlots,
      viewBoxWidth,
    );

  // Detect multi-agent handoffs between consecutive runner agents.
  const rawHandoffs: PhaseGanttHandoff[] = [];
  let prevRunnerEntry: ParsedEntry | null = null;
  let prevAgent = "";

  for (const parsed of sortedEntries) {
    if (parsed.entry.source !== "runner") {
      continue;
    }
    const currAgent = parsed.entry.agent_or_actor?.trim() ?? "";
    if (currAgent.length === 0) {
      continue;
    }

    if (prevRunnerEntry !== null && currAgent !== prevAgent) {
      let direction: HandoffDirection = "agent_handoff";
      let label = "Agent handoff";

      if (isReviewEntry(parsed.entry)) {
        direction = "author_to_reviewer";
        label = "Author → Peer Reviewer";
      } else if (isReviewEntry(prevRunnerEntry.entry)) {
        direction = "reviewer_to_author";
        label = "Peer Reviewer → Author";
      }

      const x = project(parsed.tsMs);
      const spanIndex = findContainingSpanIndex(parsed.tsMs, normalizedSpans);

      rawHandoffs.push({
        id: `handoff-${rawHandoffs.length}-${parsed.entry.ts}`,
        ts: parsed.entry.ts,
        tsMs: parsed.tsMs,
        x,
        fromAgent: prevAgent,
        toAgent: currAgent,
        event: parsed.entry.event,
        stage: parsed.entry.stage ?? null,
        direction,
        label,
        spanIndex,
      });
    }

    prevRunnerEntry = parsed;
    prevAgent = currAgent;
  }

  // Group handoffs by normalized span index for fast inspector lookup.
  const handoffsBySpan = new Map<number, PhaseGanttHandoff[]>();
  for (const handoff of rawHandoffs) {
    if (handoff.spanIndex !== null) {
      const list = handoffsBySpan.get(handoff.spanIndex) ?? [];
      list.push(handoff);
      handoffsBySpan.set(handoff.spanIndex, list);
    }
  }

  const bars: PhaseGanttBar[] = [];
  const records = new Map(
    options.loopCycles?.map((cycle) => [
      cycleKey(cycle.loop_id, cycle.cycle_number),
      cycle,
    ]),
  );
  const visibleIndexByNormalizedIndex = new Map<number, number>();
  const bucketTotals = new Map<
    PhaseBucket,
    { totalDurationMs: number; count: number }
  >();
  let minorGapCount = 0;
  let minorGapDurationMs = 0;
  let humanPauseCount = 0;
  let humanPauseDurationMs = 0;
  let hasDynamicRangeCompression = false;

  for (const slot of laidOutSlots) {
    if (slot.kind !== "span" || slot.spanIndex === null) {
      continue;
    }
    const span = normalizedSpans[slot.spanIndex]!;
    const isMinorGap = isMinorUnattributedGap(span.bucket, span.durationMs);

    // Always preserve exact per-bucket and minor-gap totals across all spans.
    const prevBucket = bucketTotals.get(span.bucket) ?? {
      totalDurationMs: 0,
      count: 0,
    };
    bucketTotals.set(span.bucket, {
      totalDurationMs: prevBucket.totalDurationMs + span.durationMs,
      count: prevBucket.count + 1,
    });

    if (isMinorGap) {
      minorGapCount += 1;
      minorGapDurationMs += span.durationMs;
      if (hideMinorUnattributedGaps) {
        continue;
      }
    }

    const meta = getBucketMeta(span.bucket);
    const isHumanPause =
      span.bucket === "human_wait" || span.bucket === "pre_claim_triage_wait";
    const pauseReasons = isHumanPause
      ? detectPauseReasons(span, sortedEntries)
      : [];
    const agents = collectSpanAgents(span, sortedEntries);
    const source = phaseSpans[span.originalIndex]!;
    const loopId = source.loop_id ?? null;
    const loopCycle = source.loop_cycle ?? null;
    const cycleAgent =
      loopId !== null && loopCycle !== null
        ? records.get(cycleKey(loopId, loopCycle))?.agent?.trim()
        : undefined;
    const displayIndex = bars.length;
    visibleIndexByNormalizedIndex.set(slot.spanIndex, displayIndex);
    const spanHandoffs = (handoffsBySpan.get(slot.spanIndex) ?? []).map(
      (handoff) => ({
        ...handoff,
        spanIndex: displayIndex,
      }),
    );
    const gapContext =
      span.bucket === "unattributed_gap"
        ? buildGapContext(slot.spanIndex, normalizedSpans, sortedEntries)
        : null;

    if (isHumanPause) {
      humanPauseCount += 1;
      humanPauseDurationMs += span.durationMs;
    }
    if (slot.compressed) {
      hasDynamicRangeCompression = true;
    }

    bars.push({
      kind: "span",
      id: `span-${slot.spanIndex}-${span.bucket}-${span.startAt}`,
      index: displayIndex,
      bucket: span.bucket,
      passKind: source.pass_kind ?? null,
      loopId,
      loopCycle,
      stage: span.stage,
      stageLabel: span.stage !== null ? formatStageLabel(span.stage) : null,
      label: meta.label,
      shortLabel: meta.shortLabel,
      startAt: span.startAt,
      endAt: span.endAt,
      startMs: span.startMs,
      endMs: span.endMs,
      durationMs: span.durationMs,
      share:
        totalSpanDurationMs > 0 ? span.durationMs / totalSpanDurationMs : 0,
      x: slot.x,
      width: slot.width,
      compressed: slot.compressed,
      isMinorGap,
      isHumanPause,
      pauseReasons,
      agents:
        cycleAgent && !agents.includes(cycleAgent)
          ? [...agents, cycleAgent]
          : agents,
      handoffs: spanHandoffs,
      gapContext,
    });
  }

  const handoffs: PhaseGanttHandoff[] = rawHandoffs.map((handoff) => ({
    ...handoff,
    spanIndex:
      handoff.spanIndex !== null
        ? (visibleIndexByNormalizedIndex.get(handoff.spanIndex) ?? null)
        : null,
  }));

  const hiddenMinorGapCount = hideMinorUnattributedGaps ? minorGapCount : 0;
  const hiddenMinorGapDurationMs = hideMinorUnattributedGaps
    ? minorGapDurationMs
    : 0;

  const presentBuckets = PHASE_SPAN_BUCKETS.filter((spec) =>
    bucketTotals.has(spec.bucket),
  ).map((spec) => {
    const totals = bucketTotals.get(spec.bucket)!;
    return {
      bucket: spec.bucket,
      label: spec.label,
      shortLabel: spec.shortLabel,
      totalDurationMs: totals.totalDurationMs,
      count: totals.count,
    };
  });

  // Compute time-axis ticks.
  const ticks: PhaseGanttTick[] = [];
  const effectiveTickCount = totalWallClockMs <= 0 ? 2 : tickCount;
  for (let i = 0; i < effectiveTickCount; i += 1) {
    const ratio = i / (effectiveTickCount - 1);
    const tsMs = domainStartMs + Math.round(totalWallClockMs * ratio);
    const x =
      i === 0 ? 0 : i === effectiveTickCount - 1 ? viewBoxWidth : project(tsMs);
    ticks.push({
      index: i,
      tsMs,
      x,
      label: formatTickLabel(
        tsMs,
        domainStartMs,
        totalWallClockMs,
        i === 0 || i === effectiveTickCount - 1,
      ),
    });
  }

  return {
    viewBoxWidth,
    viewBoxHeight,
    barY,
    barHeight,
    domainStartMs,
    domainEndMs,
    totalWallClockMs,
    totalSpanDurationMs,
    totalSpanCount: normalizedSpans.length,
    minorGapCount,
    minorGapDurationMs,
    hiddenMinorGapCount,
    hiddenMinorGapDurationMs,
    humanPauseCount,
    humanPauseDurationMs,
    hasDynamicRangeCompression,
    presentBuckets,
    bars,
    cycles: layoutCycles(
      bars,
      records,
      sortedEntries,
      project,
      domainStartMs,
      domainEndMs,
      viewBoxWidth,
      requestedMinSpanWidth,
    ),
    handoffs,
    ticks,
  };
}
