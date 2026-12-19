import { fireEvent, render, screen, within } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import {
  computePhaseGanttLayout,
  DEFAULT_GANTT_MIN_SPAN_WIDTH,
  DEFAULT_GANTT_VIEWBOX_WIDTH,
  DEFAULT_GAP_BOUNDARY_EVENT_LIMIT,
  isMinorUnattributedGap,
  MINOR_UNATTRIBUTED_GAP_THRESHOLD_MS,
  summarizePhaseSpans,
} from "./phaseGanttGeometry";
import type {
  LoopCycle,
  PhaseGanttSelection,
  PhaseSpan,
  TimelineEntry,
} from "./phaseGanttGeometry";
import { PhaseGanttTimeline } from "./PhaseGanttTimeline";

function makeFullLifecycleSpans(): PhaseSpan[] {
  return [
    {
      bucket: "pre_claim_triage_wait",
      start_at: "2026-12-10T08:00:00Z",
      end_at: "2026-12-10T09:00:00Z",
      duration_ms: 3_600_000,
    },
    {
      bucket: "active_agent_execution",
      start_at: "2026-12-10T09:00:00Z",
      end_at: "2026-12-10T09:20:00Z",
      duration_ms: 1_200_000,
    },
    {
      bucket: "remote_ci_wait",
      start_at: "2026-12-10T09:20:00Z",
      end_at: "2026-12-10T09:20:05Z",
      duration_ms: 5_000,
    },
    {
      bucket: "peer_review_queue_wait",
      start_at: "2026-12-10T09:20:05Z",
      end_at: "2026-12-10T09:35:05Z",
      duration_ms: 900_000,
    },
    {
      bucket: "human_wait",
      start_at: "2026-12-10T09:35:05Z",
      end_at: "2026-12-12T09:35:05Z",
      duration_ms: 172_800_000,
    },
  ];
}

function makeFullLifecycleEntries(): TimelineEntry[] {
  return [
    {
      ts: "2026-12-10T09:00:00Z",
      source: "git_hub",
      event: "unlabeled",
      agent_or_actor: "timfpark",
      details: { label_name: "needs-triage" },
    },
    {
      ts: "2026-12-10T09:00:05Z",
      source: "runner",
      event: "work.claimed",
      stage: "implementation",
      agent_or_actor: "octo-agent-alejandro[bot]",
      details: {},
    },
    {
      ts: "2026-12-10T09:25:00Z",
      source: "runner",
      event: "review.claimed",
      stage: "review",
      agent_or_actor: "octo-agent-beatriz[bot]",
      details: {},
    },
    {
      ts: "2026-12-10T09:34:00Z",
      source: "runner",
      event: "stage.completed",
      stage: "feedback",
      agent_or_actor: "octo-agent-alejandro[bot]",
      details: {},
    },
    {
      ts: "2026-12-10T09:35:05Z",
      source: "runner",
      event: "pr.handoff_human_merge",
      stage: "merge",
      agent_or_actor: "octo-agent-alejandro[bot]",
      details: {},
    },
  ];
}

function makeLoopSpans(): PhaseSpan[] {
  const spans = makeFullLifecycleSpans();
  const feedback = {
    pass_kind: "backward_loop",
    loop_id: "review_feedback",
    loop_cycle: 1,
  } as const;
  return [
    { ...spans[0]!, pass_kind: "pre_claim" },
    { ...spans[1]!, pass_kind: "first_pass", stage: "implementation" },
    { ...spans[2]!, ...feedback },
    { ...spans[3]!, ...feedback, stage: "feedback" },
    ...[
      "ci_fix",
      "conflict_resolution",
      "review_feedback",
      "local_check_retry",
    ].map((loopId, index): PhaseSpan => ({
      bucket: "active_agent_execution",
      start_at: `2026-12-10T09:${35 + index}:05Z`,
      end_at: `2026-12-10T09:${36 + index}:05Z`,
      duration_ms: 60_000,
      pass_kind:
        loopId === "local_check_retry" ? "intra_phase_loop" : "backward_loop",
      loop_id: loopId,
      loop_cycle: loopId === "review_feedback" ? 2 : 1,
      stage: index < 2 ? loopId : "feedback",
    })),
  ];
}

function makeRetry(cycle: number, start: string, end = start): LoopCycle {
  const duration = Date.parse(end) - Date.parse(start);
  return {
    loop_id: "local_check_retry",
    loop_kind: "intra_phase",
    cycle_number: cycle,
    trigger_node: "local_checks",
    return_node: "local_checks",
    started_at: start,
    ended_at: end,
    wall_clock_ms: duration,
    active_duration_ms: duration,
  };
}

describe("computePhaseGanttLayout", () => {
  it("groups split spans by both loop ID and cycle on the compressed time scale", () => {
    const spans = makeLoopSpans();
    const { bars, cycles, totalSpanDurationMs } = computePhaseGanttLayout(
      spans.reverse(),
    );
    expect(bars.map((bar) => bar.passKind)).toEqual([
      "pre_claim",
      "first_pass",
      "backward_loop",
      "backward_loop",
      "backward_loop",
      "backward_loop",
      "backward_loop",
      "intra_phase_loop",
    ]);
    expect(bars[2]!.compressed).toBe(true);
    expect(cycles.map(({ loopId, loopCycle }) => [loopId, loopCycle])).toEqual([
      ["review_feedback", 1],
      ["ci_fix", 1],
      ["conflict_resolution", 1],
      ["review_feedback", 2],
      ["local_check_retry", 1],
    ]);
    expect(cycles[0]!.x).toBe(bars[2]!.x);
    expect(cycles[0]!.width).toBeCloseTo(bars[2]!.width + bars[3]!.width);
    expect(cycles[0]).toMatchObject({
      startAt: bars[2]!.startAt,
      endAt: bars[3]!.endAt,
      durationMs: 905_000,
    });
    expect(totalSpanDurationMs).toBe(
      spans.reduce((sum, span) => sum + span.duration_ms, 0),
    );
  });

  it("preserves recorded zero duration and falls back to span timing for invalid records", () => {
    const span = makeLoopSpans().at(-1)!;
    const record = makeRetry(1, span.start_at, span.end_at);
    const layout = (cycle: LoopCycle) =>
      computePhaseGanttLayout([span], [], { loopCycles: [cycle] }).cycles[0];

    expect(layout({ ...record, wall_clock_ms: 0 })?.durationMs).toBe(0);
    for (const invalid of [
      { ...record, started_at: "invalid", wall_clock_ms: 1 },
      { ...record, started_at: span.end_at, ended_at: span.start_at },
      { ...record, wall_clock_ms: -1 },
      { ...record, wall_clock_ms: Number.NaN },
    ]) {
      expect(layout(invalid)).toMatchObject({
        startAt: span.start_at,
        endAt: span.end_at,
        durationMs: span.duration_ms,
      });
    }
  });

  it("breaks equal retry overlaps by earliest execution start, then stage name", () => {
    const loopSpans = makeLoopSpans();
    const ci = loopSpans[4]!;
    const conflict = loopSpans[5]!;
    const retry = makeRetry(1, ci.start_at, conflict.end_at);
    const stages = (spans: PhaseSpan[]) =>
      computePhaseGanttLayout(spans, [], { loopCycles: [retry] }).cycles.find(
        (cycle) => cycle.loopId === "local_check_retry",
      )?.stages;

    expect(stages([{ ...ci, stage: "feedback" }, conflict])).toEqual([
      "feedback",
    ]);
    expect(stages([{ ...ci, stage: "feedback" }, ci])).toEqual(["ci_fix"]);
  });

  it("uses half-open execution bounds for point retries and never borrows a neighboring stage", () => {
    const spans = makeLoopSpans().slice(3, 6);
    const wait = spans[0]!;
    const ci = spans[1]!;
    const conflict = spans[2]!;
    const layout = computePhaseGanttLayout(spans, [], {
      loopCycles: [
        makeRetry(1, wait.start_at, wait.end_at),
        makeRetry(2, ci.start_at),
        makeRetry(3, conflict.start_at),
        makeRetry(4, conflict.end_at),
      ],
    });
    expect(
      layout.cycles
        .filter((cycle) => cycle.loopId === "local_check_retry")
        .map((cycle) => cycle.stages),
    ).toEqual([
      ["local_checks"],
      ["ci_fix"],
      ["conflict_resolution"],
      ["local_checks"],
    ]);
  });

  it("keeps nested retries clickable on a compressed feedback span without moving its bracket", () => {
    const spans: PhaseSpan[] = [
      {
        bucket: "active_agent_execution",
        stage: "feedback",
        pass_kind: "backward_loop",
        loop_id: "review_feedback",
        loop_cycle: 1,
        start_at: "2026-12-10T09:30:05Z",
        end_at: "2026-12-10T09:35:05Z",
        duration_ms: 300_000,
      },
      makeFullLifecycleSpans()[4]!,
    ];
    const { bars, cycles } = computePhaseGanttLayout(spans, [], {
      minSpanWidth: 14,
      loopCycles: [
        makeRetry(2, "2026-12-10T09:30:06Z"),
        makeRetry(1, "2026-12-10T09:30:05Z", "2026-12-10T09:30:05.250Z"),
      ],
    });
    expect(bars[0]!.compressed).toBe(true);
    expect(
      cycles.find((cycle) => cycle.passKind === "backward_loop"),
    ).toMatchObject({
      x: bars[0]!.x,
      width: bars[0]!.width,
    });
    const retries = cycles.filter(
      (cycle) => cycle.passKind === "intra_phase_loop",
    );
    expect(retries).toMatchObject([
      { loopCycle: 1, durationMs: 250, x: 0, width: 14 },
      { loopCycle: 2, durationMs: 0, x: 14, width: 14 },
    ]);
  });

  it("fits dense retries at the domain end alongside span-backed controls and excludes outside records", () => {
    const span = makeLoopSpans().at(-1)!;
    const { cycles } = computePhaseGanttLayout([span], [], {
      viewBoxWidth: 30,
      loopCycles: [
        makeRetry(2, "2026-12-10T09:39:04.999Z"),
        makeRetry(3, span.end_at),
        makeRetry(4, "2026-12-10T09:39:05.001Z"),
        makeRetry(5, "2026-12-10T09:38:04Z"),
      ],
    });
    expect(cycles).toMatchObject([
      { loopCycle: 1, x: 0, width: 10 },
      { loopCycle: 2, x: 10, width: 10 },
      { loopCycle: 3, x: 20, width: 10 },
    ]);
  });

  it("returns an empty layout for 0 spans or invalid timestamps", () => {
    const empty = computePhaseGanttLayout([]);
    expect(empty.bars).toHaveLength(0);
    expect(empty.handoffs).toHaveLength(0);
    expect(empty.ticks).toHaveLength(0);
    expect(empty.domainStartMs).toBeNull();
    expect(empty.domainEndMs).toBeNull();

    const invalid = computePhaseGanttLayout([
      {
        bucket: "active_agent_execution",
        start_at: "not-a-timestamp",
        end_at: "2026-12-10T09:00:00Z",
        duration_ms: 1000,
      },
    ]);
    expect(invalid.bars).toHaveLength(0);
  });

  it("handles single-span timelines by spanning the full viewBoxWidth even at zero duration", () => {
    const single: PhaseSpan[] = [
      {
        bucket: "active_agent_execution",
        start_at: "2026-12-10T09:00:00Z",
        end_at: "2026-12-10T09:00:00Z",
        duration_ms: 0,
      },
    ];
    const layout = computePhaseGanttLayout(single);

    expect(layout.bars).toHaveLength(1);
    expect(layout.bars[0]!.x).toBe(0);
    expect(layout.bars[0]!.width).toBe(DEFAULT_GANTT_VIEWBOX_WIDTH);
    expect(layout.bars[0]!.compressed).toBe(false);
    expect(layout.ticks).toHaveLength(2);
  });

  it("enforces minimum bar width under extreme dynamic-range compression without overlap or overflow", () => {
    const spans = makeFullLifecycleSpans();
    const layout = computePhaseGanttLayout(spans, makeFullLifecycleEntries(), {
      viewBoxWidth: 800,
      minSpanWidth: 14,
    });

    expect(layout.bars).toHaveLength(5);
    expect(layout.hasDynamicRangeCompression).toBe(true);

    // 5-second CI wait next to a 2-day human_wait must still be clamped to >= 14px.
    const ciBar = layout.bars.find((bar) => bar.bucket === "remote_ci_wait");
    expect(ciBar).toBeDefined();
    expect(ciBar!.width).toBeGreaterThanOrEqual(14);
    expect(ciBar!.compressed).toBe(true);

    // 2-day human_wait dominates width and is not compressed.
    const humanBar = layout.bars.find((bar) => bar.bucket === "human_wait");
    expect(humanBar).toBeDefined();
    expect(humanBar!.width).toBeGreaterThan(600);
    expect(humanBar!.compressed).toBe(false);

    // Bars are strictly ordered, non-overlapping, and cover [0, 800].
    let expectedX = 0;
    for (const bar of layout.bars) {
      expect(bar.x).toBeCloseTo(expectedX, 6);
      expect(bar.width).toBeGreaterThanOrEqual(14 - 1e-6);
      expectedX += bar.width;
    }
    expect(expectedX).toBeCloseTo(800, 6);
  });

  it("sorts out-of-order spans chronologically and enriches human pauses and multi-agent handoffs", () => {
    const spans = makeFullLifecycleSpans().reverse();
    const layout = computePhaseGanttLayout(spans, makeFullLifecycleEntries());

    expect(layout.bars.map((bar) => bar.bucket)).toEqual([
      "pre_claim_triage_wait",
      "active_agent_execution",
      "remote_ci_wait",
      "peer_review_queue_wait",
      "human_wait",
    ]);

    expect(layout.humanPauseCount).toBe(2);
    expect(layout.bars[0]!.isHumanPause).toBe(true);
    expect(layout.bars[0]!.pauseReasons).toEqual(["needs-triage"]);
    expect(layout.bars[4]!.isHumanPause).toBe(true);
    expect(layout.bars[4]!.pauseReasons).toContain("pr.handoff_human_merge");

    // Author -> Peer Reviewer -> Author handoffs.
    expect(layout.handoffs).toHaveLength(2);
    expect(layout.handoffs[0]!.direction).toBe("author_to_reviewer");
    expect(layout.handoffs[0]!.fromAgent).toBe("octo-agent-alejandro[bot]");
    expect(layout.handoffs[0]!.toAgent).toBe("octo-agent-beatriz[bot]");
    expect(layout.handoffs[0]!.x).toBeGreaterThanOrEqual(0);
    expect(layout.handoffs[0]!.x).toBeLessThanOrEqual(
      DEFAULT_GANTT_VIEWBOX_WIDTH,
    );

    expect(layout.handoffs[1]!.direction).toBe("reviewer_to_author");
    expect(layout.handoffs[1]!.fromAgent).toBe("octo-agent-beatriz[bot]");
    expect(layout.handoffs[1]!.toAgent).toBe("octo-agent-alejandro[bot]");
  });

  it("detects needs-clarification and needs-human label pauses on human_wait spans", () => {
    const spans: PhaseSpan[] = [
      {
        bucket: "human_wait",
        start_at: "2026-12-10T10:00:00Z",
        end_at: "2026-12-10T12:00:00Z",
        duration_ms: 7_200_000,
      },
      {
        bucket: "human_wait",
        start_at: "2026-12-10T14:00:00Z",
        end_at: "2026-12-10T15:00:00Z",
        duration_ms: 3_600_000,
      },
    ];
    const entries: TimelineEntry[] = [
      {
        ts: "2026-12-10T10:00:00Z",
        source: "git_hub",
        event: "labeled",
        agent_or_actor: "octo-agent-alejandro[bot]",
        details: { label_name: "needs-clarification" },
      },
      {
        ts: "2026-12-10T12:00:00Z",
        source: "git_hub",
        event: "unlabeled",
        agent_or_actor: "timfpark",
        details: { label_name: "needs-clarification" },
      },
      {
        ts: "2026-12-10T14:00:00Z",
        source: "git_hub",
        event: "labeled",
        agent_or_actor: "octo-agent-alejandro[bot]",
        details: { label_name: "needs-human" },
      },
    ];

    const layout = computePhaseGanttLayout(spans, entries);
    expect(layout.bars[0]!.pauseReasons).toEqual(["needs-clarification"]);
    expect(layout.bars[1]!.pauseReasons).toEqual(["needs-human"]);
    expect(layout.bars[0]!.width).toBeGreaterThanOrEqual(
      DEFAULT_GANTT_MIN_SPAN_WIDTH,
    );
  });

  it("propagates optional pipeline stage onto PhaseGanttBar and formats known and custom stages", () => {
    const spans: PhaseSpan[] = [
      {
        bucket: "active_agent_execution",
        stage: "readiness",
        start_at: "2026-12-10T09:00:00Z",
        end_at: "2026-12-10T09:02:00Z",
        duration_ms: 120_000,
      },
      {
        bucket: "active_agent_execution",
        stage: "implementation",
        start_at: "2026-12-10T09:02:00Z",
        end_at: "2026-12-10T09:12:00Z",
        duration_ms: 600_000,
      },
      {
        bucket: "remote_ci_wait",
        start_at: "2026-12-10T09:12:00Z",
        end_at: "2026-12-10T09:15:00Z",
        duration_ms: 180_000,
      },
      {
        bucket: "active_agent_execution",
        stage: "custom_verify",
        start_at: "2026-12-10T09:15:00Z",
        end_at: "2026-12-10T09:17:00Z",
        duration_ms: 120_000,
      },
    ];

    const layout = computePhaseGanttLayout(spans);
    expect(layout.bars).toHaveLength(4);
    expect(layout.bars[0]!.stage).toBe("readiness");
    expect(layout.bars[0]!.stageLabel).toBe("Stage 2 · Readiness");
    expect(layout.bars[1]!.stage).toBe("implementation");
    expect(layout.bars[1]!.stageLabel).toBe("Stage 3 · Implementation");
    expect(layout.bars[2]!.stage).toBeNull();
    expect(layout.bars[2]!.stageLabel).toBeNull();
    expect(layout.bars[3]!.stage).toBe("custom_verify");
    expect(layout.bars[3]!.stageLabel).toBe("Custom Verify");
  });

  it("keeps sub-second and negligible unattributed_gap spans proportional while expanding meaningful gaps", () => {
    // 2-day timeline with:
    // - 36ms sub-second unattributed_gap sliver
    // - 4s negligible unattributed_gap (< 10s and < 1% of wall-clock)
    // - 15s meaningful unattributed_gap (>= 10s)
    // - 2-day human_wait
    const spans: PhaseSpan[] = [
      {
        bucket: "active_agent_execution",
        stage: "implementation",
        start_at: "2026-12-10T09:00:00.000Z",
        end_at: "2026-12-10T09:30:00.000Z",
        duration_ms: 1_800_000,
      },
      {
        bucket: "unattributed_gap",
        start_at: "2026-12-10T09:30:00.000Z",
        end_at: "2026-12-10T09:30:00.036Z",
        duration_ms: 36,
      },
      {
        bucket: "remote_ci_wait",
        start_at: "2026-12-10T09:30:00.036Z",
        end_at: "2026-12-10T09:35:00.036Z",
        duration_ms: 300_000,
      },
      {
        bucket: "unattributed_gap",
        start_at: "2026-12-10T09:35:00.036Z",
        end_at: "2026-12-10T09:35:04.036Z",
        duration_ms: 4_000,
      },
      {
        bucket: "peer_review_queue_wait",
        start_at: "2026-12-10T09:35:04.036Z",
        end_at: "2026-12-10T09:50:04.036Z",
        duration_ms: 900_000,
      },
      {
        bucket: "unattributed_gap",
        start_at: "2026-12-10T09:50:04.036Z",
        end_at: "2026-12-10T09:50:19.036Z",
        duration_ms: 15_000,
      },
      {
        bucket: "human_wait",
        start_at: "2026-12-10T09:50:19.036Z",
        end_at: "2026-12-12T09:50:19.036Z",
        duration_ms: 172_800_000,
      },
    ];

    const layout = computePhaseGanttLayout(spans, [], {
      viewBoxWidth: 800,
      minSpanWidth: 12,
    });

    const subSecondGap = layout.bars[1]!;
    const shortNegligibleGap = layout.bars[3]!;
    const meaningfulGap = layout.bars[5]!;

    // Tiny gaps are NOT inflated to minSpanWidth (12) and are not flagged compressed.
    expect(subSecondGap.durationMs).toBe(36);
    expect(subSecondGap.width).toBeLessThan(0.1);
    expect(subSecondGap.compressed).toBe(false);

    expect(shortNegligibleGap.durationMs).toBe(4_000);
    expect(shortNegligibleGap.width).toBeLessThan(1);
    expect(shortNegligibleGap.compressed).toBe(false);

    // Meaningful (>= 10s) gap stays expanded to minSpanWidth for clickability.
    expect(meaningfulGap.durationMs).toBe(15_000);
    expect(meaningfulGap.width).toBeGreaterThanOrEqual(12);
    expect(meaningfulGap.compressed).toBe(true);

    // Exact gap totals are preserved in presentBuckets and totalSpanDurationMs.
    const gapSummary = layout.presentBuckets.find(
      (b) => b.bucket === "unattributed_gap",
    );
    expect(gapSummary?.totalDurationMs).toBe(36 + 4_000 + 15_000);
    expect(gapSummary?.count).toBe(3);

    // Bars remain contiguous and fill [0, 800].
    let expectedX = 0;
    for (const bar of layout.bars) {
      expect(bar.x).toBeCloseTo(expectedX, 6);
      expectedX += bar.width;
    }
    expect(expectedX).toBeCloseTo(800, 6);
  });

  it("expands a short unattributed_gap when it represents at least 1% of wall-clock duration", () => {
    // 5s gap out of 400s total (1.25% >= 1%, raw proportional width = 10 < 12).
    const spans: PhaseSpan[] = [
      {
        bucket: "active_agent_execution",
        start_at: "2026-12-10T09:00:00Z",
        end_at: "2026-12-10T09:03:00Z",
        duration_ms: 180_000,
      },
      {
        bucket: "unattributed_gap",
        start_at: "2026-12-10T09:03:00Z",
        end_at: "2026-12-10T09:03:05Z",
        duration_ms: 5_000,
      },
      {
        bucket: "remote_ci_wait",
        start_at: "2026-12-10T09:03:05Z",
        end_at: "2026-12-10T09:06:40Z",
        duration_ms: 215_000,
      },
    ];

    const layout = computePhaseGanttLayout(spans, [], {
      viewBoxWidth: 800,
      minSpanWidth: 12,
    });

    expect(layout.bars[1]!.width).toBeCloseTo(12, 6);
    expect(layout.bars[1]!.compressed).toBe(true);
  });

  it("evaluates minimum-width locking against a consistent per-pass snapshot on dense timelines", () => {
    const spans: PhaseSpan[] = [];
    let cursorMs = Date.parse("2026-12-10T09:00:00.000Z");

    const pushSpan = (bucket: PhaseSpan["bucket"], durationMs: number) => {
      const startAt = new Date(cursorMs).toISOString();
      cursorMs += durationMs;
      const endAt = new Date(cursorMs).toISOString();
      spans.push({
        bucket,
        start_at: startAt,
        end_at: endAt,
        duration_ms: durationMs,
      });
    };

    for (let i = 0; i < 40; i += 1) {
      pushSpan("remote_ci_wait", 10_000);
    }
    for (let i = 0; i < 20; i += 1) {
      pushSpan("active_agent_execution", 30_000);
    }
    pushSpan("unattributed_gap", 36);

    const layout = computePhaseGanttLayout(spans, [], {
      viewBoxWidth: 800,
      minSpanWidth: 12,
    });

    expect(layout.bars).toHaveLength(61);

    // 40 short 10s spans lock at minSpanWidth (12).
    for (let i = 0; i < 40; i += 1) {
      expect(layout.bars[i]!.width).toBeCloseTo(12, 6);
      expect(layout.bars[i]!.compressed).toBe(true);
    }

    // 20 longer 30s spans retain their proportional share (~16 units each) rather than locking at 12.
    const expectedLongWidth = (30_000 / 600_036) * 320;
    for (let i = 40; i < 60; i += 1) {
      expect(layout.bars[i]!.width).toBeCloseTo(expectedLongWidth, 6);
      expect(layout.bars[i]!.width).toBeGreaterThan(15);
      expect(layout.bars[i]!.compressed).toBe(false);
    }

    // The 36ms unattributed_gap stays tiny (< 1 unit) instead of absorbing leftover width.
    const gapBar = layout.bars[60]!;
    expect(gapBar.bucket).toBe("unattributed_gap");
    expect(gapBar.width).toBeLessThan(1);
    expect(gapBar.width).toBeCloseTo((36 / 600_036) * 320, 6);
    expect(gapBar.compressed).toBe(false);

    // Bars remain contiguous and fill the entire [0, 800] viewBox.
    let expectedX = 0;
    for (const bar of layout.bars) {
      expect(bar.x).toBeCloseTo(expectedX, 6);
      expectedX += bar.width;
    }
    expect(expectedX).toBeCloseTo(800, 6);
  });

  it("attaches adjacent phase labels and capped non-heartbeat boundary events to unattributed_gap bars", () => {
    const spans: PhaseSpan[] = [
      {
        bucket: "active_agent_execution",
        stage: "implementation",
        start_at: "2026-12-10T09:00:00.000Z",
        end_at: "2026-12-10T09:10:00.000Z",
        duration_ms: 600_000,
      },
      {
        bucket: "unattributed_gap",
        start_at: "2026-12-10T09:10:00.000Z",
        end_at: "2026-12-10T09:10:30.000Z",
        duration_ms: 30_000,
      },
      {
        bucket: "peer_review_queue_wait",
        start_at: "2026-12-10T09:10:30.000Z",
        end_at: "2026-12-10T09:20:30.000Z",
        duration_ms: 600_000,
      },
    ];

    const entries: TimelineEntry[] = [
      // Outside -1s tolerance: excluded.
      {
        ts: "2026-12-10T09:09:58.500Z",
        source: "runner",
        event: "stage.started",
        stage: "implementation",
        agent_or_actor: "octo-agent-alejandro[bot]",
        details: {},
      },
      // Heartbeat inside window: excluded.
      {
        ts: "2026-12-10T09:10:05.000Z",
        source: "runner",
        event: "runner.heartbeat",
        stage: "implementation",
        agent_or_actor: "octo-agent-alejandro[bot]",
        details: {},
      },
      // 7 non-heartbeat events within [startMs - 1000, endMs + 1000] to verify cap.
      {
        ts: "2026-12-10T09:09:59.500Z",
        source: "runner",
        event: "stage.completed",
        stage: "implementation",
        agent_or_actor: "octo-agent-alejandro[bot]",
        details: {},
      },
      {
        ts: "2026-12-10T09:10:00.200Z",
        source: "runner",
        event: "pr.opened",
        stage: "implementation",
        agent_or_actor: "octo-agent-alejandro[bot]",
        details: {},
      },
      {
        ts: "2026-12-10T09:10:10.000Z",
        source: "git_hub",
        event: "labeled",
        agent_or_actor: "octo-agent-alejandro[bot]",
        details: { label_name: "needs-review" },
      },
      {
        ts: "2026-12-10T09:10:15.000Z",
        source: "git_hub",
        event: "check_suite.requested",
        agent_or_actor: null,
        details: {},
      },
      {
        ts: "2026-12-10T09:10:20.000Z",
        source: "runner",
        event: "work.released",
        agent_or_actor: "octo-agent-alejandro[bot]",
        details: {},
      },
      {
        ts: "2026-12-10T09:10:29.800Z",
        source: "runner",
        event: "review.queued",
        agent_or_actor: "octo-agent-beatriz[bot]",
        details: {},
      },
      {
        ts: "2026-12-10T09:10:30.800Z",
        source: "runner",
        event: "review.claimed",
        stage: "review",
        agent_or_actor: "octo-agent-beatriz[bot]",
        details: {},
      },
      // Outside +1s tolerance: excluded.
      {
        ts: "2026-12-10T09:10:31.500Z",
        source: "runner",
        event: "review.started",
        stage: "review",
        agent_or_actor: "octo-agent-beatriz[bot]",
        details: {},
      },
    ];

    const layout = computePhaseGanttLayout(spans, entries);
    expect(layout.bars[0]!.gapContext).toBeNull();
    expect(layout.bars[2]!.gapContext).toBeNull();

    const gapCtx = layout.bars[1]!.gapContext;
    expect(gapCtx).not.toBeNull();
    expect(gapCtx!.prevPhaseLabel).toBe(
      "Active agent execution (Stage 3 · Implementation)",
    );
    expect(gapCtx!.nextPhaseLabel).toBe("Peer review queue wait");
    expect(gapCtx!.totalBoundaryEventCount).toBe(7);
    expect(gapCtx!.boundaryEvents).toHaveLength(
      DEFAULT_GAP_BOUNDARY_EVENT_LIMIT,
    );
    expect(gapCtx!.boundaryEvents.map((ev) => ev.event)).toEqual([
      "stage.completed",
      "pr.opened",
      "labeled",
      "check_suite.requested",
      "work.released",
    ]);
    expect(
      gapCtx!.boundaryEvents.some((ev) => ev.event === "runner.heartbeat"),
    ).toBe(false);
  });

  it("hides minor unattributed_gap spans under 60_000ms while preserving exact totals and contiguous wall-clock layout", () => {
    expect(MINOR_UNATTRIBUTED_GAP_THRESHOLD_MS).toBe(60_000);
    expect(isMinorUnattributedGap("unattributed_gap", 36)).toBe(true);
    expect(isMinorUnattributedGap("unattributed_gap", 59_999)).toBe(true);
    expect(isMinorUnattributedGap("unattributed_gap", 60_000)).toBe(false);
    expect(isMinorUnattributedGap("remote_ci_wait", 5_000)).toBe(false);

    const spans: PhaseSpan[] = [
      {
        bucket: "active_agent_execution",
        stage: "implementation",
        start_at: "2026-12-10T09:00:00.000Z",
        end_at: "2026-12-10T09:20:00.000Z",
        duration_ms: 1_200_000,
      },
      {
        bucket: "unattributed_gap",
        start_at: "2026-12-10T09:20:00.000Z",
        end_at: "2026-12-10T09:20:00.036Z",
        duration_ms: 36,
      },
      {
        bucket: "remote_ci_wait",
        start_at: "2026-12-10T09:20:00.036Z",
        end_at: "2026-12-10T09:25:00.036Z",
        duration_ms: 300_000,
      },
      {
        bucket: "unattributed_gap",
        start_at: "2026-12-10T09:25:00.036Z",
        end_at: "2026-12-10T09:26:00.035Z",
        duration_ms: 59_999,
      },
      {
        bucket: "peer_review_queue_wait",
        start_at: "2026-12-10T09:26:00.035Z",
        end_at: "2026-12-10T09:46:00.035Z",
        duration_ms: 1_200_000,
      },
      {
        bucket: "unattributed_gap",
        start_at: "2026-12-10T09:46:00.035Z",
        end_at: "2026-12-10T09:47:00.035Z",
        duration_ms: 60_000,
      },
      {
        bucket: "human_wait",
        start_at: "2026-12-10T09:47:00.035Z",
        end_at: "2026-12-11T09:47:00.035Z",
        duration_ms: 86_400_000,
      },
    ];

    const summary = summarizePhaseSpans(spans);
    expect(summary).toEqual({
      totalCount: 7,
      minorGapCount: 2,
      minorGapDurationMs: 60_035,
    });

    const hiddenLayout = computePhaseGanttLayout(spans, [], {
      viewBoxWidth: 800,
      minSpanWidth: 12,
      hideMinorUnattributedGaps: true,
    });
    const fullLayout = computePhaseGanttLayout(spans, [], {
      viewBoxWidth: 800,
      minSpanWidth: 12,
      hideMinorUnattributedGaps: false,
    });

    // Only the 5 non-minor spans (including the exact 60_000ms gap) appear in bars.
    expect(hiddenLayout.totalSpanCount).toBe(7);
    expect(hiddenLayout.minorGapCount).toBe(2);
    expect(hiddenLayout.minorGapDurationMs).toBe(60_035);
    expect(hiddenLayout.hiddenMinorGapCount).toBe(2);
    expect(hiddenLayout.hiddenMinorGapDurationMs).toBe(60_035);
    expect(hiddenLayout.bars).toHaveLength(5);
    expect(hiddenLayout.bars.map((bar) => bar.index)).toEqual([0, 1, 2, 3, 4]);
    expect(hiddenLayout.bars.map((bar) => bar.bucket)).toEqual([
      "active_agent_execution",
      "remote_ci_wait",
      "peer_review_queue_wait",
      "unattributed_gap",
      "human_wait",
    ]);

    // 60_000ms gap remains expanded for clickability and has isMinorGap = false.
    const boundaryGapBar = hiddenLayout.bars[3]!;
    expect(boundaryGapBar.durationMs).toBe(60_000);
    expect(boundaryGapBar.isMinorGap).toBe(false);
    expect(boundaryGapBar.width).toBeGreaterThanOrEqual(12);

    // Exact wall-clock bounds, total span duration, and unattributed_gap bucket totals are identical.
    expect(hiddenLayout.domainStartMs).toBe(fullLayout.domainStartMs);
    expect(hiddenLayout.domainEndMs).toBe(fullLayout.domainEndMs);
    expect(hiddenLayout.totalWallClockMs).toBe(fullLayout.totalWallClockMs);
    expect(hiddenLayout.totalSpanDurationMs).toBe(
      fullLayout.totalSpanDurationMs,
    );
    expect(hiddenLayout.presentBuckets).toEqual(fullLayout.presentBuckets);
    const gapBucket = hiddenLayout.presentBuckets.find(
      (entry) => entry.bucket === "unattributed_gap",
    );
    expect(gapBucket?.totalDurationMs).toBe(36 + 59_999 + 60_000);
    expect(gapBucket?.count).toBe(3);

    // Visible bars keep stable IDs across toggling minor gaps on/off.
    const ciHidden = hiddenLayout.bars[1]!;
    const ciFull = fullLayout.bars[2]!;
    expect(ciHidden.id).toBe(ciFull.id);
    expect(ciHidden.share).toBeCloseTo(ciFull.share, 10);
  });
});

describe("PhaseGanttTimeline component", () => {
  it("shows only CI Fix when it covers most of a record-only retry", () => {
    const spans = makeLoopSpans();
    const feedback: PhaseSpan = {
      ...spans[3]!,
      bucket: "active_agent_execution",
    };
    render(
      <PhaseGanttTimeline
        phaseSpans={[feedback, spans[4]!]}
        loopCycles={[
          makeRetry(1, "2026-12-10T09:34:55Z", "2026-12-10T09:35:35Z"),
        ]}
      />,
    );
    fireEvent.focus(screen.getByRole("button", { name: /^Intra-phase retry/ }));
    expect(
      within(screen.getByTestId("phase-gantt-inspector")).getByText(
        "Stages: Stage 5 · CI Fix",
      ),
    ).toBeInTheDocument();
  });

  it("keeps pinned cycle timing when revealing leading and trailing minor gaps", () => {
    const onChange = vi.fn<(selection: PhaseGanttSelection | null) => void>();
    const record: LoopCycle = {
      ...makeRetry(1, "2026-12-10T09:00:00Z", "2026-12-10T09:01:00Z"),
      loop_id: "review_feedback",
      loop_kind: "backward",
      trigger_node: "review",
      return_node: "feedback",
      active_duration_ms: 40_000,
    };
    const feedback = {
      pass_kind: "backward_loop",
      loop_id: record.loop_id,
      loop_cycle: record.cycle_number,
    } as const;
    const spans: PhaseSpan[] = [
      {
        ...feedback,
        bucket: "unattributed_gap",
        start_at: record.started_at,
        end_at: "2026-12-10T09:00:10Z",
        duration_ms: 10_000,
      },
      {
        ...feedback,
        bucket: "active_agent_execution",
        stage: "feedback",
        start_at: "2026-12-10T09:00:10Z",
        end_at: "2026-12-10T09:00:50Z",
        duration_ms: 40_000,
      },
      {
        ...feedback,
        bucket: "unattributed_gap",
        start_at: "2026-12-10T09:00:50Z",
        end_at: record.ended_at,
        duration_ms: 10_000,
      },
    ];
    render(
      <PhaseGanttTimeline
        phaseSpans={spans}
        loopCycles={[record]}
        onActiveSelectionChange={onChange}
      />,
    );
    fireEvent.click(
      screen.getByRole("button", {
        name: /^Backward loop · Review feedback #1/,
      }),
    );
    const inspector = screen.getByTestId("phase-gantt-inspector");
    function expectRecordedTiming() {
      expect(inspector).toHaveTextContent("Duration 1m 00s");
      expect(inspector).toHaveTextContent(
        "2026-12-10 09:00:00 UTC → 2026-12-10 09:01:00 UTC",
      );
      expect(onChange).toHaveBeenLastCalledWith(
        expect.objectContaining({
          kind: "cycle",
          startAt: record.started_at,
          endAt: record.ended_at,
          durationMs: record.wall_clock_ms,
        }),
      );
    }
    expect(screen.getAllByTestId(/^gantt-bar-/)).toHaveLength(1);
    expectRecordedTiming();
    onChange.mockClear();
    fireEvent.click(screen.getByTestId("phase-gantt-minor-gap-toggle"));
    expect(screen.getAllByTestId(/^gantt-bar-/)).toHaveLength(3);
    expectRecordedTiming();
  });

  it("previews and pins loop brackets and lower retries without moving controls below the inspector", () => {
    const onChange = vi.fn<(selection: PhaseGanttSelection | null) => void>();
    const spans = makeLoopSpans();
    const { container, rerender } = render(
      <PhaseGanttTimeline
        phaseSpans={spans}
        entries={makeFullLifecycleEntries()}
        traceId="first"
        onActiveSelectionChange={onChange}
      />,
    );
    const svg = screen.getByRole("group", { name: /Horizontal wall-clock/ });
    const inspector = screen.getByTestId("phase-gantt-inspector");
    expect(inspector).toHaveAttribute("aria-live", "polite");
    expect(container.querySelector("[style], svg text")).toBeNull();
    expect(svg.querySelectorAll("path[role=button]")).toHaveLength(4);
    for (const control of within(svg).getAllByRole("button")) {
      expect(control).toHaveAttribute("tabindex", "0");
      expect(control).toHaveAttribute("aria-pressed", "false");
      expect(control).toAppearBefore(inspector);
    }
    const feedback = within(svg).getByRole("button", {
      name: /^Backward loop · Review feedback #1/,
    });
    const repair = within(svg).getByRole("button", {
      name: /^Backward loop · CI repair/,
    });
    const conflict = within(svg).getByRole("button", {
      name: /^Backward loop · Conflict resolution/,
    });
    const retry = within(svg).getByRole("button", {
      name: /^Intra-phase retry · Local check retry/,
    });
    const retrySpan = screen.getByTestId("gantt-bar-7");
    expect(Number(retry.getAttribute("y"))).toBeGreaterThan(
      Number(retrySpan.getAttribute("y")) +
        Number(retrySpan.getAttribute("height")),
    );
    fireEvent.mouseEnter(screen.getByTestId("gantt-bar-0"));
    expect(inspector).toHaveTextContent("Pre-claim");
    fireEvent.mouseEnter(screen.getByTestId("gantt-bar-1"));
    expect(inspector).toHaveTextContent("First pass");
    fireEvent.mouseLeave(screen.getByTestId("gantt-bar-1"));
    fireEvent.focus(feedback);
    expect(inspector).toHaveTextContent(
      "Backward loop · Review feedback #1 (review_feedback)",
    );
    expect(inspector).toHaveTextContent("Stage 5 · Feedback");
    expect(inspector).toHaveTextContent("octo-agent-beatriz[bot]");
    expect(onChange).toHaveBeenLastCalledWith(
      expect.objectContaining({
        kind: "cycle",
        loopId: "review_feedback",
        loopCycle: 1,
        startAt: spans[2]!.start_at,
        endAt: spans[3]!.end_at,
      }),
    );
    fireEvent.keyDown(feedback, { key: "Enter" });
    fireEvent.blur(feedback);
    expect(feedback).toHaveAttribute("aria-pressed", "true");
    fireEvent.mouseEnter(repair);
    expect(inspector).toHaveTextContent("CI repair #1 (ci_fix)");
    fireEvent.mouseLeave(repair);
    expect(inspector).toHaveTextContent("Review feedback #1");
    fireEvent.mouseEnter(conflict);
    fireEvent.click(conflict);
    fireEvent.mouseLeave(conflict);
    expect(conflict).toHaveAttribute("aria-pressed", "true");
    expect(feedback).toHaveAttribute("aria-pressed", "false");
    expect(inspector).toHaveTextContent("Conflict resolution #1");
    fireEvent.keyDown(conflict, { key: " " });
    expect(conflict).toHaveAttribute("aria-pressed", "false");
    expect(onChange).toHaveBeenLastCalledWith(null);
    fireEvent.click(retry);
    expect(inspector).toHaveTextContent(
      "Local check retry #1 (local_check_retry)",
    );
    fireEvent.focus(retrySpan);
    expect(onChange).toHaveBeenLastCalledWith(
      expect.objectContaining({
        kind: "span",
        passKind: "intra_phase_loop",
        loopId: "local_check_retry",
      }),
    );
    for (const row of screen.getAllByTestId(/^gantt-table-row-/)) {
      expect(row).toAppearBefore(inspector);
    }
    rerender(
      <PhaseGanttTimeline
        phaseSpans={spans}
        traceId="second"
        onActiveSelectionChange={onChange}
      />,
    );
    expect(onChange).toHaveBeenLastCalledWith(null);
    expect(screen.getByTestId("phase-gantt-inspector")).toHaveTextContent(
      "8 phase spans",
    );
  });

  it("renders strictly geometric SVG with zero inline styles, human-pause highlights, handoff markers, and companion table", () => {
    const { container } = render(
      <PhaseGanttTimeline
        phaseSpans={makeFullLifecycleSpans()}
        entries={makeFullLifecycleEntries()}
        traceId="trace-timfpark-fabrica-166"
      />,
    );

    const svg = screen.getByRole("group", {
      name: /Horizontal wall-clock phase-span timeline with 5 spans/,
    });
    expect(svg.tagName.toLowerCase()).toBe("svg");

    // Strictly geometric SVG: zero <text> elements inside <svg>.
    expect(svg.querySelectorAll("text")).toHaveLength(0);
    // 1 track + 2 human pause highlight bands + 5 span bars = 8 rects.
    expect(svg.querySelectorAll("rect")).toHaveLength(8);
    // 5 bar titles + 2 handoff diamond titles = 7 native <title> elements.
    expect(svg.querySelectorAll("title")).toHaveLength(7);
    // 2 handoff diamond markers.
    expect(svg.querySelectorAll("polygon")).toHaveLength(2);

    // Strict CSP invariant: zero inline style attributes anywhere in the rendered tree.
    expect(container.querySelectorAll("[style]")).toHaveLength(0);

    // Human pause bands exist for triage (0) and human_wait (4).
    expect(screen.getByTestId("gantt-human-pause-band-0")).toBeInTheDocument();
    expect(screen.getByTestId("gantt-human-pause-band-4")).toBeInTheDocument();

    // Multi-agent handoff summary strip rendered in HTML.
    const handoffStrip = screen.getByTestId("phase-gantt-handoffs");
    expect(handoffStrip).toHaveTextContent("Multi-agent handoffs (2)");
    expect(handoffStrip).toHaveTextContent(
      "octo-agent-alejandro[bot] → octo-agent-beatriz[bot]",
    );

    // Compression indicator shown in HTML axis summary.
    expect(screen.getByTestId("phase-gantt-axis")).toHaveTextContent(
      "Short spans expanded for inspectability",
    );

    // Companion span table lists all 5 spans.
    const table = screen.getByRole("table", { name: "Wall-clock phase spans" });
    expect(within(table).getAllByRole("row")).toHaveLength(6); // 1 header + 5 data rows
  });

  it("synchronizes focusable SVG controls with keyboard-accessible span controls in the companion table", () => {
    render(
      <PhaseGanttTimeline
        phaseSpans={makeFullLifecycleSpans()}
        entries={makeFullLifecycleEntries()}
        traceId="trace-timfpark-fabrica-166"
      />,
    );

    const svg = screen.getByRole("group", {
      name: /Horizontal wall-clock phase-span timeline with 5 spans/,
    });

    expect(within(svg).getAllByRole("button")).toHaveLength(5);
    for (let index = 0; index < 5; index += 1) {
      const bar = screen.getByTestId(`gantt-bar-${index}`);
      expect(bar).toHaveAttribute("tabindex", "0");
      expect(bar).toHaveAccessibleName(new RegExp(`^Span #${index + 1}:`));
      expect(bar.querySelector("title")).not.toBeNull();
    }

    // Companion table provides keyboard-focusable native <button> controls with aria-pressed for every span.
    const table = screen.getByRole("table", { name: "Wall-clock phase spans" });
    const buttons = within(table).getAllByRole("button");
    expect(buttons).toHaveLength(5);

    const inspector = screen.getByTestId("phase-gantt-inspector");
    for (const button of buttons) {
      expect(button).toHaveAttribute("aria-pressed", "false");
    }

    // Focusing a table button previews the span in the live inspector; blurring restores summary.
    const humanButton = screen.getByRole("button", {
      name: "Inspect span #5: Human wait",
    });
    const humanBar = screen.getByTestId("gantt-bar-4");
    fireEvent.keyDown(humanBar, { key: " " });
    expect(humanButton).toHaveAttribute("aria-pressed", "true");
    fireEvent.keyDown(humanBar, { key: "Enter" });
    expect(humanButton).toHaveAttribute("aria-pressed", "false");
    fireEvent.focus(humanButton);
    expect(inspector).toHaveTextContent("Span #5 · Human wait");
    expect(inspector).toHaveTextContent("Human pause: pr.handoff_human_merge");

    fireEvent.blur(humanButton);
    expect(inspector).toHaveTextContent("5 phase spans");

    // Activating the button pins the span and updates aria-pressed.
    fireEvent.click(humanButton);
    expect(humanButton).toHaveAttribute("aria-pressed", "true");
    expect(inspector).toHaveTextContent("Span #5 · Human wait");

    // Activating again toggles the pin off.
    fireEvent.click(humanButton);
    expect(humanButton).toHaveAttribute("aria-pressed", "false");
    expect(inspector).toHaveTextContent("5 phase spans");
  });

  it("keeps the expanding inspector after all bars and table rows during hover and pinning", () => {
    render(
      <PhaseGanttTimeline
        phaseSpans={makeFullLifecycleSpans()}
        entries={makeFullLifecycleEntries()}
      />,
    );

    const inspector = screen.getByTestId("phase-gantt-inspector");
    const humanRow = screen.getByTestId("gantt-table-row-4");
    fireEvent.mouseEnter(humanRow);
    expect(inspector).toHaveTextContent("Human pause: pr.handoff_human_merge");
    for (const trigger of screen.getAllByTestId(/^gantt-(bar|table-row)-/)) {
      expect(trigger).toAppearBefore(inspector);
    }

    fireEvent.click(humanRow);
    fireEvent.mouseLeave(humanRow);
    expect(within(humanRow).getByRole("button")).toHaveAttribute(
      "aria-pressed",
      "true",
    );
    expect(inspector).toHaveTextContent("Human pause: pr.handoff_human_merge");
    expect(humanRow).toAppearBefore(inspector);
  });

  it("synchronizes docked span inspector on SVG hover/click and companion table controls", () => {
    render(
      <PhaseGanttTimeline
        phaseSpans={makeFullLifecycleSpans()}
        entries={makeFullLifecycleEntries()}
        traceId="trace-timfpark-fabrica-166"
      />,
    );

    const inspector = screen.getByTestId("phase-gantt-inspector");
    expect(inspector).toHaveTextContent("5 phase spans");
    expect(inspector).toHaveTextContent("trace-timfpark-fabrica-166");

    // Hovering the tiny 5s CI bar updates the docked inspector.
    const ciBar = screen.getByTestId("gantt-bar-2");
    fireEvent.mouseEnter(ciBar);
    expect(inspector).toHaveTextContent("Span #3 · Remote CI wait");
    expect(inspector).toHaveTextContent("Duration 5.0s");
    expect(inspector).toHaveTextContent(
      "Bar expanded to minimum clickable width",
    );

    fireEvent.mouseLeave(ciBar);
    expect(inspector).toHaveTextContent("5 phase spans");

    // Clicking the human_wait SVG bar pins it in the inspector and syncs table aria-pressed state.
    const humanBar = screen.getByTestId("gantt-bar-4");
    const humanButton = screen.getByRole("button", {
      name: "Inspect span #5: Human wait",
    });
    fireEvent.click(humanBar);
    expect(humanButton).toHaveAttribute("aria-pressed", "true");
    expect(inspector).toHaveTextContent("Span #5 · Human wait");
    expect(inspector).toHaveTextContent("Human pause: pr.handoff_human_merge");

    // Clicking the companion table button for Span #1 switches pin to Span #1.
    const triageButton = screen.getByRole("button", {
      name: "Inspect span #1: Pre-claim triage wait",
    });
    fireEvent.click(triageButton);
    expect(humanButton).toHaveAttribute("aria-pressed", "false");
    expect(triageButton).toHaveAttribute("aria-pressed", "true");
    expect(inspector).toHaveTextContent("Span #1 · Pre-claim triage wait");
    expect(inspector).toHaveTextContent("Human pause: needs-triage");

    // Clicking Clear selection unpins and restores summary view.
    fireEvent.click(screen.getByRole("button", { name: "Clear selection" }));
    expect(triageButton).toHaveAttribute("aria-pressed", "false");
    expect(inspector).toHaveTextContent("5 phase spans");
  });

  it("renders a clean empty state when no spans exist", () => {
    const { container } = render(<PhaseGanttTimeline phaseSpans={[]} />);
    expect(screen.getByText("No phase spans computed yet")).toBeInTheDocument();
    expect(container.querySelector("svg")).toBeNull();
    expect(container.querySelectorAll("[style]")).toHaveLength(0);
  });

  it("renders untrusted actor and label payloads strictly as text without XSS injection", () => {
    const maliciousAgent = "<script>window.__xss=1</script>bot[bot]";
    const maliciousLabel = '<img src=x onerror="alert(1)">';
    const spans: PhaseSpan[] = [
      {
        bucket: "active_agent_execution",
        start_at: "2026-12-10T09:00:00Z",
        end_at: "2026-12-10T09:10:00Z",
        duration_ms: 600_000,
      },
      {
        bucket: "peer_review_queue_wait",
        start_at: "2026-12-10T09:10:00Z",
        end_at: "2026-12-10T09:20:00Z",
        duration_ms: 600_000,
      },
    ];
    const entries: TimelineEntry[] = [
      {
        ts: "2026-12-10T09:01:00Z",
        source: "runner",
        event: "work.claimed",
        stage: "implementation",
        agent_or_actor: maliciousAgent,
        details: { label_name: maliciousLabel },
      },
      {
        ts: "2026-12-10T09:12:00Z",
        source: "runner",
        event: "review.claimed",
        stage: "review",
        agent_or_actor: "octo-agent-beatriz[bot]",
        details: {},
      },
    ];

    const { container } = render(
      <PhaseGanttTimeline phaseSpans={spans} entries={entries} />,
    );

    expect(container.querySelector("script")).toBeNull();
    expect(container.querySelector("img")).toBeNull();
    expect(container.querySelectorAll("[style]")).toHaveLength(0);
    expect(screen.getAllByText(maliciousAgent).length).toBeGreaterThan(0);
  });

  it("displays attributed pipeline stages in SVG tooltips, docked inspector, and companion Stage column", () => {
    const spans: PhaseSpan[] = [
      {
        bucket: "active_agent_execution",
        stage: "readiness",
        start_at: "2026-12-10T09:00:00Z",
        end_at: "2026-12-10T09:02:00Z",
        duration_ms: 120_000,
      },
      {
        bucket: "active_agent_execution",
        stage: "implementation",
        start_at: "2026-12-10T09:02:00Z",
        end_at: "2026-12-10T09:12:00Z",
        duration_ms: 600_000,
      },
      {
        bucket: "remote_ci_wait",
        start_at: "2026-12-10T09:12:00Z",
        end_at: "2026-12-10T09:15:00Z",
        duration_ms: 180_000,
      },
      {
        bucket: "active_agent_execution",
        start_at: "2026-12-10T09:15:00Z",
        end_at: "2026-12-10T09:16:00Z",
        duration_ms: 60_000,
      },
    ];

    const { container } = render(<PhaseGanttTimeline phaseSpans={spans} />);

    // Strictly geometric SVG with zero <text> and zero inline styles.
    const svg = screen.getByRole("group", {
      name: /Horizontal wall-clock phase-span timeline with 4 spans/,
    });
    expect(svg.querySelectorAll("text")).toHaveLength(0);
    expect(container.querySelectorAll("[style]")).toHaveLength(0);

    // SVG <title> tooltips include formatted stage for stage-attributed execution spans.
    expect(
      screen.getByTestId("gantt-bar-0").querySelector("title")?.textContent,
    ).toContain("Span #1: Active agent execution (Stage 2 · Readiness)");
    expect(
      screen.getByTestId("gantt-bar-1").querySelector("title")?.textContent,
    ).toContain("Span #2: Active agent execution (Stage 3 · Implementation)");
    expect(
      screen.getByTestId("gantt-bar-2").querySelector("title")?.textContent,
    ).toContain("Span #3: Remote CI wait ·");
    expect(
      screen.getByTestId("gantt-bar-3").querySelector("title")?.textContent,
    ).toContain("Span #4: Active agent execution ·");

    // Hovering a stage-attributed bar shows the formatted stage in the docked inspector.
    const inspector = screen.getByTestId("phase-gantt-inspector");
    fireEvent.mouseEnter(screen.getByTestId("gantt-bar-1"));
    expect(inspector).toHaveTextContent("Span #2 · Active agent execution");
    expect(inspector).toHaveTextContent("Stage 3 · Implementation");

    // Companion table includes a dedicated Stage column with "—" for unattributed/non-execution spans.
    const table = screen.getByRole("table", { name: "Wall-clock phase spans" });
    expect(
      within(table).getByRole("columnheader", { name: "Stage" }),
    ).toBeInTheDocument();

    const row0Cells = within(
      screen.getByTestId("gantt-table-row-0"),
    ).getAllByRole("cell");
    const row1Cells = within(
      screen.getByTestId("gantt-table-row-1"),
    ).getAllByRole("cell");
    const row2Cells = within(
      screen.getByTestId("gantt-table-row-2"),
    ).getAllByRole("cell");
    const row3Cells = within(
      screen.getByTestId("gantt-table-row-3"),
    ).getAllByRole("cell");

    expect(row0Cells[2]).toHaveTextContent("Stage 2 · Readiness");
    expect(row1Cells[2]).toHaveTextContent("Stage 3 · Implementation");
    expect(row2Cells[2]).toHaveTextContent("—");
    expect(row3Cells[2]).toHaveTextContent("—");
  });

  it("renders adjacent phase labels and non-heartbeat boundary events in the inspector for unattributed_gap spans", () => {
    const spans: PhaseSpan[] = [
      {
        bucket: "active_agent_execution",
        stage: "implementation",
        start_at: "2026-12-10T09:00:00.000Z",
        end_at: "2026-12-10T09:20:00.000Z",
        duration_ms: 1_200_000,
      },
      {
        bucket: "unattributed_gap",
        start_at: "2026-12-10T09:20:00.000Z",
        end_at: "2026-12-10T09:20:00.036Z",
        duration_ms: 36,
      },
      {
        bucket: "remote_ci_wait",
        start_at: "2026-12-10T09:20:00.036Z",
        end_at: "2026-12-10T09:30:00.036Z",
        duration_ms: 600_000,
      },
      {
        bucket: "unattributed_gap",
        start_at: "2026-12-10T09:30:00.036Z",
        end_at: "2026-12-10T09:31:15.036Z",
        duration_ms: 75_000,
      },
      {
        bucket: "peer_review_queue_wait",
        start_at: "2026-12-10T09:31:15.036Z",
        end_at: "2026-12-10T10:31:15.036Z",
        duration_ms: 3_600_000,
      },
    ];

    const entries: TimelineEntry[] = [
      {
        ts: "2026-12-10T09:20:00.010Z",
        source: "runner",
        event: "stage.completed",
        stage: "implementation",
        agent_or_actor: "octo-agent-alejandro[bot]",
        details: {},
      },
      {
        ts: "2026-12-10T09:30:00.500Z",
        source: "runner",
        event: "runner.heartbeat",
        agent_or_actor: "octo-agent-alejandro[bot]",
        details: {},
      },
      {
        ts: "2026-12-10T09:30:00.800Z",
        source: "git_hub",
        event: "check_suite.completed",
        agent_or_actor: "github-actions[bot]",
        details: {},
      },
      {
        ts: "2026-12-10T09:30:15.000Z",
        source: "runner",
        event: "ci.passed",
        agent_or_actor: "octo-agent-alejandro[bot]",
        details: {},
      },
      {
        ts: "2026-12-10T09:30:30.000Z",
        source: "git_hub",
        event: "labeled",
        agent_or_actor: "octo-agent-alejandro[bot]",
        details: { label_name: "needs-review" },
      },
      {
        ts: "2026-12-10T09:30:45.000Z",
        source: "runner",
        event: "pr.ready_for_review",
        agent_or_actor: "octo-agent-alejandro[bot]",
        details: {},
      },
      {
        ts: "2026-12-10T09:31:00.000Z",
        source: "runner",
        event: "work.released",
        agent_or_actor: "octo-agent-alejandro[bot]",
        details: {},
      },
      {
        ts: "2026-12-10T09:31:15.200Z",
        source: "runner",
        event: "review.claimed",
        stage: "review",
        agent_or_actor: "octo-agent-beatriz[bot]",
        details: {},
      },
    ];

    const { container } = render(
      <PhaseGanttTimeline phaseSpans={spans} entries={entries} />,
    );

    // Strict CSP: zero inline styles and zero SVG <text> elements.
    expect(container.querySelectorAll("[style]")).toHaveLength(0);
    expect(container.querySelectorAll("svg text")).toHaveLength(0);

    // By default, the 36ms minor gap is hidden while the 75s (>= 60s) gap is visible at index 2.
    expect(screen.queryByTestId("gantt-bar-4")).not.toBeInTheDocument();
    const meaningfulWidth = Number(
      screen.getByTestId("gantt-bar-2").getAttribute("width"),
    );
    expect(meaningfulWidth).toBeGreaterThanOrEqual(
      DEFAULT_GANTT_MIN_SPAN_WIDTH,
    );

    const inspector = screen.getByTestId("phase-gantt-inspector");

    // Hovering the visible 75s unattributed_gap bar shows adjacent phases and capped boundary events.
    fireEvent.mouseEnter(screen.getByTestId("gantt-bar-2"));
    const gapDiagnostics = screen.getByTestId("phase-gantt-gap-diagnostics");
    expect(gapDiagnostics).toHaveTextContent(
      "Between: Remote CI wait → Peer review queue wait",
    );
    expect(gapDiagnostics).toHaveTextContent("check_suite.completed");
    expect(gapDiagnostics).toHaveTextContent("github-actions[bot]");
    expect(gapDiagnostics).toHaveTextContent("ci.passed");
    expect(gapDiagnostics).toHaveTextContent("+1 more");
    expect(gapDiagnostics).not.toHaveTextContent("runner.heartbeat");

    // Clicking pins the 75s gap span and preserves diagnostics after mouse leave.
    fireEvent.click(screen.getByTestId("gantt-bar-2"));
    fireEvent.mouseLeave(screen.getByTestId("gantt-bar-2"));
    expect(inspector).toHaveTextContent("Span #3 · Unattributed gap");
    expect(screen.getByTestId("phase-gantt-gap-diagnostics")).toHaveTextContent(
      "Remote CI wait → Peer review queue wait",
    );

    // Revealing minor gaps shows the 36ms sliver uninflated in SVG and inspectable in the table.
    fireEvent.click(
      screen.getByRole("button", { name: "Show minor gaps (< 1m)" }),
    );
    const sliverWidth = Number(
      screen.getByTestId("gantt-bar-1").getAttribute("width"),
    );
    expect(sliverWidth).toBeLessThan(1);

    const sliverRowCells = within(
      screen.getByTestId("gantt-table-row-1"),
    ).getAllByRole("cell");
    expect(sliverRowCells[4]).toHaveTextContent("36ms");

    // Focusing the revealed 36ms gap row in the companion table shows its stage-qualified adjacent phases.
    const sliverButton = screen.getByRole("button", {
      name: "Inspect span #2: Unattributed gap",
    });
    fireEvent.focus(sliverButton);
    expect(screen.getByTestId("phase-gantt-gap-diagnostics")).toHaveTextContent(
      "Between: Active agent execution (Stage 3 · Implementation) → Remote CI wait",
    );
    expect(screen.getByTestId("phase-gantt-gap-diagnostics")).toHaveTextContent(
      "stage.completed",
    );

    // Focusing a non-gap span hides gap diagnostics.
    fireEvent.focus(
      screen.getByRole("button", {
        name: "Inspect span #1: Active agent execution (Stage 3 · Implementation)",
      }),
    );
    expect(
      screen.queryByTestId("phase-gantt-gap-diagnostics"),
    ).not.toBeInTheDocument();
  });

  it("hides minor < 1m unattributed_gap spans by default, toggles them on demand, preserves exact totals, and clears pinned minor gaps on re-hide", () => {
    const spans: PhaseSpan[] = [
      {
        bucket: "active_agent_execution",
        stage: "implementation",
        start_at: "2026-12-10T09:00:00.000Z",
        end_at: "2026-12-10T09:10:00.000Z",
        duration_ms: 600_000,
      },
      {
        bucket: "unattributed_gap",
        start_at: "2026-12-10T09:10:00.000Z",
        end_at: "2026-12-10T09:10:00.036Z",
        duration_ms: 36,
      },
      {
        bucket: "remote_ci_wait",
        start_at: "2026-12-10T09:10:00.036Z",
        end_at: "2026-12-10T09:15:00.036Z",
        duration_ms: 300_000,
      },
      {
        bucket: "unattributed_gap",
        start_at: "2026-12-10T09:15:00.036Z",
        end_at: "2026-12-10T09:15:04.736Z",
        duration_ms: 4_700,
      },
      {
        bucket: "peer_review_queue_wait",
        start_at: "2026-12-10T09:15:04.736Z",
        end_at: "2026-12-10T09:25:04.736Z",
        duration_ms: 600_000,
      },
      {
        bucket: "unattributed_gap",
        start_at: "2026-12-10T09:25:04.736Z",
        end_at: "2026-12-10T09:26:04.735Z",
        duration_ms: 59_999,
      },
      {
        bucket: "unattributed_gap",
        start_at: "2026-12-10T09:26:04.735Z",
        end_at: "2026-12-10T09:27:04.735Z",
        duration_ms: 60_000,
      },
      {
        bucket: "unattributed_gap",
        start_at: "2026-12-10T09:27:04.735Z",
        end_at: "2026-12-10T09:28:15.935Z",
        duration_ms: 71_200,
      },
      {
        bucket: "human_wait",
        start_at: "2026-12-10T09:28:15.935Z",
        end_at: "2026-12-10T10:28:15.935Z",
        duration_ms: 3_600_000,
      },
    ];

    const { container } = render(
      <PhaseGanttTimeline
        phaseSpans={spans}
        traceId="trace-timfpark-fabrica-224"
      />,
    );

    // 3 minor gaps (36ms + 4.7s + 59.999s = 64_735ms = 1m 04s) are hidden; 6 spans remain visible.
    const svg = screen.getByRole("group", {
      name: /Horizontal wall-clock phase-span timeline with 6 spans \(3 minor unattributed gaps under 1 minute hidden\)/,
    });
    expect(svg.querySelectorAll("text")).toHaveLength(0);
    expect(container.querySelectorAll("[style]")).toHaveLength(0);

    const table = screen.getByRole("table", { name: "Wall-clock phase spans" });
    expect(within(table).getAllByRole("row")).toHaveLength(7); // 1 header + 6 visible spans

    // Contiguous 1..6 row indices in the companion table.
    for (let i = 0; i < 6; i += 1) {
      const cells = within(
        screen.getByTestId(`gantt-table-row-${i}`),
      ).getAllByRole("cell");
      expect(cells[0]).toHaveTextContent(String(i + 1));
    }

    // 60_000ms (1m 00s) and 71_200ms (1m 11s) gaps remain visible and inspectable by default.
    expect(
      within(screen.getByTestId("gantt-table-row-3")).getAllByRole("cell")[4],
    ).toHaveTextContent("1m 00s");
    expect(
      within(screen.getByTestId("gantt-table-row-4")).getAllByRole("cell")[4],
    ).toHaveTextContent("1m 11s");

    // Toggle displays hidden count and summed duration (64_735ms -> 1m 04s).
    const toggle = screen.getByRole("button", {
      name: "Show minor gaps (< 1m)",
    });
    expect(toggle).toHaveAttribute("aria-pressed", "false");
    expect(
      screen.getByTestId("phase-gantt-minor-gap-summary"),
    ).toHaveTextContent("3 hidden · 1m 04s");

    // Exact total unattributed_gap duration (36 + 4_700 + 59_999 + 60_000 + 71_200 = 195_935ms -> 3m 15s) preserved in legend.
    const legend = screen.getByRole("list", { name: "Phase timeline legend" });
    expect(legend).toHaveTextContent("Unattributed3m 15s");

    const inspector = screen.getByTestId("phase-gantt-inspector");
    expect(inspector).toHaveTextContent("6 of 9 phase spans shown");

    // Reveal minor gaps via toggle.
    fireEvent.click(toggle);
    expect(toggle).toHaveAttribute("aria-pressed", "true");
    expect(
      screen.getByTestId("phase-gantt-minor-gap-summary"),
    ).toHaveTextContent("3 shown · 1m 04s");
    expect(within(table).getAllByRole("row")).toHaveLength(10); // 1 header + 9 spans
    expect(inspector).toHaveTextContent("9 phase spans");
    expect(legend).toHaveTextContent("Unattributed3m 15s");

    // Pin the revealed 4.7s minor gap (row index 3 -> Span #4).
    const minorGapButton = screen.getByRole("button", {
      name: "Inspect span #4: Unattributed gap",
    });
    fireEvent.click(minorGapButton);
    expect(minorGapButton).toHaveAttribute("aria-pressed", "true");
    expect(inspector).toHaveTextContent("Span #4 · Unattributed gap");
    expect(inspector).toHaveTextContent("Duration 4.7s");

    // Toggling minor gaps back off clears the pinned minor-gap selection cleanly.
    fireEvent.click(toggle);
    expect(toggle).toHaveAttribute("aria-pressed", "false");
    expect(within(table).getAllByRole("row")).toHaveLength(7);
    expect(inspector).toHaveTextContent("6 of 9 phase spans shown");
    expect(inspector).not.toHaveTextContent("Duration 4.7s");

    // Re-enabling minor gaps does not resurrect the cleared minor-gap pin.
    fireEvent.click(toggle);
    expect(inspector).toHaveTextContent("9 phase spans");
    expect(
      screen.getByRole("button", { name: "Inspect span #4: Unattributed gap" }),
    ).toHaveAttribute("aria-pressed", "false");
  });

  it("omits the minor-gaps toggle when no < 1m unattributed_gap spans exist", () => {
    const spans: PhaseSpan[] = [
      ...makeFullLifecycleSpans(),
      {
        bucket: "unattributed_gap",
        start_at: "2026-12-12T09:35:05Z",
        end_at: "2026-12-12T09:36:05Z",
        duration_ms: 60_000,
      },
    ];

    render(<PhaseGanttTimeline phaseSpans={spans} />);
    expect(
      screen.queryByTestId("phase-gantt-minor-gap-controls"),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "Show minor gaps (< 1m)" }),
    ).not.toBeInTheDocument();
  });

  it("renders gracefully without an empty-timeline notice when all spans are minor unattributed_gap spans", () => {
    const onlyMinorGaps: PhaseSpan[] = [
      {
        bucket: "unattributed_gap",
        start_at: "2026-12-10T09:00:00.000Z",
        end_at: "2026-12-10T09:00:12.000Z",
        duration_ms: 12_000,
      },
      {
        bucket: "unattributed_gap",
        start_at: "2026-12-10T09:00:12.000Z",
        end_at: "2026-12-10T09:00:37.000Z",
        duration_ms: 25_000,
      },
    ];

    const { container } = render(
      <PhaseGanttTimeline phaseSpans={onlyMinorGaps} />,
    );

    // Must NOT render the misleading "No phase spans computed yet" empty state.
    expect(
      screen.queryByText("No phase spans computed yet"),
    ).not.toBeInTheDocument();
    expect(container.querySelectorAll("[style]")).toHaveLength(0);

    // Timeline frame, legend totals, and toggle remain present and exact.
    expect(
      screen.getByRole("group", {
        name: /Horizontal wall-clock phase-span timeline with 0 spans \(2 minor unattributed gaps under 1 minute hidden\)/,
      }),
    ).toBeInTheDocument();
    expect(screen.getByTestId("phase-gantt-inspector")).toHaveTextContent(
      "0 of 2 phase spans shown · 37.0s total coverage",
    );
    expect(
      screen.getByRole("list", { name: "Phase timeline legend" }),
    ).toHaveTextContent("Unattributed37.0s");
    expect(
      screen.getByText("All phase spans are minor unattributed gaps (< 1m)"),
    ).toBeInTheDocument();

    const toggle = screen.getByRole("button", {
      name: "Show minor gaps (< 1m)",
    });
    expect(
      screen.getByTestId("phase-gantt-minor-gap-summary"),
    ).toHaveTextContent("2 hidden · 37.0s");

    // Clicking the toggle reveals the companion table and bars.
    fireEvent.click(toggle);
    const table = screen.getByRole("table", { name: "Wall-clock phase spans" });
    expect(within(table).getAllByRole("row")).toHaveLength(3); // 1 header + 2 rows
    expect(screen.getByTestId("gantt-bar-0")).toBeInTheDocument();
    expect(screen.getByTestId("gantt-bar-1")).toBeInTheDocument();
  });
});
