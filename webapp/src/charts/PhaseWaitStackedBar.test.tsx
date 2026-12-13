import { fireEvent, render, screen } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import {
  computePhaseWaitBarLayout,
  DEFAULT_PHASE_BAR_MIN_SEGMENT_WIDTH,
  DEFAULT_PHASE_BAR_VIEWBOX_WIDTH,
  PHASE_WAIT_BUCKETS,
} from "./phaseWaitGeometry";
import type {
  DurationDistribution,
  PhaseBreakdownSummary,
} from "./phaseWaitGeometry";
import { PhaseWaitStackedBar } from "./PhaseWaitStackedBar";

function dist(
  meanMs: number | null,
  overrides: Partial<DurationDistribution> = {},
): DurationDistribution {
  return {
    count: meanMs !== null && meanMs > 0 ? 5 : 0,
    mean_ms: meanMs,
    p50_ms: meanMs !== null ? meanMs * 0.8 : null,
    p90_ms: meanMs !== null ? meanMs * 1.4 : null,
    p95_ms: meanMs !== null ? meanMs * 1.6 : null,
    ...overrides,
  };
}

function makeEmptyBreakdown(): PhaseBreakdownSummary {
  return {
    pre_claim_triage_wait_ms: dist(null),
    pre_claim_backlog_wait_ms: dist(null),
    active_agent_execution_ms: dist(null),
    remote_ci_wait_ms: dist(null),
    peer_review_queue_wait_ms: dist(null),
    human_wait_ms: dist(null),
    unattributed_gap_ms: dist(null),
    rework_ms: dist(null),
  };
}

function makeFullBreakdown(): PhaseBreakdownSummary {
  return {
    pre_claim_triage_wait_ms: dist(60_000),
    pre_claim_backlog_wait_ms: dist(120_000),
    active_agent_execution_ms: dist(300_000),
    remote_ci_wait_ms: dist(180_000),
    peer_review_queue_wait_ms: dist(240_000),
    human_wait_ms: dist(90_000),
    unattributed_gap_ms: dist(10_000),
    rework_ms: dist(450_000, { count: 2 }),
  };
}

describe("computePhaseWaitBarLayout", () => {
  it("computes contiguous 7-bucket geometry summing to viewBoxWidth and excludes orthogonal rework_ms", () => {
    const breakdown = makeFullBreakdown();
    const layout = computePhaseWaitBarLayout(breakdown);

    expect(PHASE_WAIT_BUCKETS).toHaveLength(7);
    expect(layout.totalMeanMs).toBe(1_000_000);
    expect(layout.segments).toHaveLength(7);

    const totalShare = layout.segments.reduce((sum, seg) => sum + seg.share, 0);
    expect(totalShare).toBeCloseTo(1, 6);

    const totalWidth = layout.segments.reduce((sum, seg) => sum + seg.width, 0);
    expect(totalWidth).toBeCloseTo(DEFAULT_PHASE_BAR_VIEWBOX_WIDTH, 6);

    // Adjacent segments touch without gaps or overlaps.
    let expectedX = 0;
    for (const seg of layout.segments) {
      expect(seg.x).toBeCloseTo(expectedX, 6);
      expect(seg.width).toBeGreaterThanOrEqual(
        DEFAULT_PHASE_BAR_MIN_SEGMENT_WIDTH - 1e-6,
      );
      expectedX += seg.width;
    }
    expect(expectedX).toBeCloseTo(DEFAULT_PHASE_BAR_VIEWBOX_WIDTH, 6);
  });

  it("handles zero-total breakdown cleanly with no segments", () => {
    const breakdown: PhaseBreakdownSummary = {
      ...makeEmptyBreakdown(),
      rework_ms: dist(120_000),
    };
    const layout = computePhaseWaitBarLayout(breakdown);

    expect(layout.totalMeanMs).toBe(0);
    expect(layout.segments).toHaveLength(0);
    expect(layout.buckets).toHaveLength(7);
    for (const bucket of layout.buckets) {
      expect(bucket.share).toBe(0);
    }
  });

  it("handles single-bucket breakdown by spanning full viewBoxWidth", () => {
    const breakdown: PhaseBreakdownSummary = {
      ...makeEmptyBreakdown(),
      active_agent_execution_ms: dist(240_000),
    };
    const layout = computePhaseWaitBarLayout(breakdown);

    expect(layout.totalMeanMs).toBe(240_000);
    expect(layout.segments).toHaveLength(1);
    expect(layout.segments[0]!.bucket).toBe("active_agent_execution");
    expect(layout.segments[0]!.x).toBe(0);
    expect(layout.segments[0]!.width).toBe(DEFAULT_PHASE_BAR_VIEWBOX_WIDTH);
    expect(layout.segments[0]!.share).toBe(1);
  });

  it("clamps tiny positive buckets to minSegmentWidth without overlapping or overflowing", () => {
    const breakdown: PhaseBreakdownSummary = {
      ...makeEmptyBreakdown(),
      pre_claim_triage_wait_ms: dist(1),
      active_agent_execution_ms: dist(10_000_000),
      unattributed_gap_ms: dist(2),
    };
    const layout = computePhaseWaitBarLayout(breakdown, {
      viewBoxWidth: 640,
      minSegmentWidth: 10,
    });

    expect(layout.segments).toHaveLength(3);
    expect(layout.segments[0]!.width).toBeGreaterThanOrEqual(10);
    expect(layout.segments[2]!.width).toBeGreaterThanOrEqual(10);

    const last = layout.segments[layout.segments.length - 1]!;
    expect(last.x + last.width).toBeCloseTo(640, 6);
    expect(layout.segments[1]!.x).toBeCloseTo(
      layout.segments[0]!.x + layout.segments[0]!.width,
      6,
    );
    expect(layout.segments[2]!.x).toBeCloseTo(
      layout.segments[1]!.x + layout.segments[1]!.width,
      6,
    );
  });
});

describe("PhaseWaitStackedBar component", () => {
  it("renders strictly geometric SVG with zero inline styles, HTML legend, companion table, and orthogonal rework callout", () => {
    const { container } = render(
      <PhaseWaitStackedBar breakdown={makeFullBreakdown()} />,
    );

    const svg = screen.getByRole("img", {
      name: /7-bucket additive mean phase-wait breakdown/,
    });
    expect(svg.tagName.toLowerCase()).toBe("svg");

    // Strictly geometric SVG: rects, lines, and native titles only — no <text> elements.
    expect(svg.querySelectorAll("text")).toHaveLength(0);
    // 1 background track + 7 segment rects.
    expect(svg.querySelectorAll("rect")).toHaveLength(8);
    expect(svg.querySelectorAll("title")).toHaveLength(7);
    expect(svg.querySelectorAll("line")).toHaveLength(6);

    // Strict CSP invariant: zero inline style attributes anywhere.
    expect(container.querySelectorAll("[style]")).toHaveLength(0);

    // Companion table renders all 7 phase buckets and percentile columns.
    expect(
      screen.getByRole("table", {
        name: "7-bucket wall-clock phase-wait distributions",
      }),
    ).toBeInTheDocument();
    expect(screen.getByText("Active agent execution")).toBeInTheDocument();
    expect(screen.getByText("Peer review queue wait")).toBeInTheDocument();

    // Orthogonal rework callout is rendered separately.
    const reworkCallout = screen.getByTestId("rework-callout");
    expect(reworkCallout).toHaveTextContent(
      /Rework time \(orthogonal to stacked bar\)/,
    );
    expect(reworkCallout).toHaveTextContent("7m 30s");
  });

  it("updates the docked HTML inspector when a legend bucket is focused or clicked", () => {
    render(<PhaseWaitStackedBar breakdown={makeFullBreakdown()} />);

    const inspector = screen.getByTestId("phase-wait-inspector");
    expect(inspector).toHaveTextContent(
      /Total additive mean across 7 phase buckets/,
    );

    const ciButton = screen.getByRole("button", { name: /CI wait/ });
    fireEvent.click(ciButton);

    expect(ciButton).toHaveAttribute("aria-pressed", "true");
    expect(inspector).toHaveTextContent("Remote CI wait");
    expect(inspector).toHaveTextContent("Mean 3m 00s (18.0%)");
    expect(inspector).toHaveTextContent("n=5");

    // Clicking again unpins back to total view.
    fireEvent.click(ciButton);
    expect(ciButton).toHaveAttribute("aria-pressed", "false");
    expect(inspector).toHaveTextContent(
      /Total additive mean across 7 phase buckets/,
    );
  });

  it("renders an accessible empty notice when total additive mean is zero", () => {
    const { container } = render(
      <PhaseWaitStackedBar breakdown={makeEmptyBreakdown()} />,
    );

    expect(
      screen.getByText("No phase-wait breakdown recorded"),
    ).toBeInTheDocument();
    expect(container.querySelector("svg")).toBeNull();
    expect(container.querySelectorAll("[style]")).toHaveLength(0);
  });
});
