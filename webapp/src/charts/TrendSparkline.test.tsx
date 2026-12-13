import { fireEvent, render, screen } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import {
  computeSparklineLayout,
  DEFAULT_SPARKLINE_PADDING_X,
  DEFAULT_SPARKLINE_PADDING_Y,
  DEFAULT_SPARKLINE_VIEWBOX_HEIGHT,
  DEFAULT_SPARKLINE_VIEWBOX_WIDTH,
} from "./sparklineGeometry";
import type { SparklineInputSample } from "./sparklineGeometry";
import { TrendSparkline } from "./TrendSparkline";

const NEWEST_FIRST_SAMPLES: ReadonlyArray<SparklineInputSample> = [
  {
    ts: "2026-12-12T12:00:00Z",
    duration_ms: 4_000,
    status: "ok",
    detail: "exit 0",
  },
  {
    ts: "2026-12-12T11:00:00Z",
    duration_ms: 2_000,
    status: "fail",
    detail: "exit 1",
  },
  {
    ts: "2026-12-12T10:00:00Z",
    duration_ms: 1_000,
    status: "ok",
    detail: "exit 0",
  },
];

describe("computeSparklineLayout", () => {
  it("reverses newest-first API samples into chronological left-to-right order", () => {
    const layout = computeSparklineLayout(NEWEST_FIRST_SAMPLES);

    expect(layout.points).toHaveLength(3);
    expect(layout.isFlat).toBe(false);
    expect(layout.minMs).toBe(1_000);
    expect(layout.maxMs).toBe(4_000);
    expect(layout.earliestMs).toBe(1_000);
    expect(layout.latestMs).toBe(4_000);

    // Oldest sample (1000ms) is at left-bottom; newest sample (4000ms) is at right-top.
    const first = layout.points[0]!;
    const middle = layout.points[1]!;
    const last = layout.points[2]!;

    expect(first.ts).toBe("2026-12-12T10:00:00Z");
    expect(first.x).toBe(DEFAULT_SPARKLINE_PADDING_X);
    expect(first.y).toBe(
      DEFAULT_SPARKLINE_VIEWBOX_HEIGHT - DEFAULT_SPARKLINE_PADDING_Y,
    );

    expect(middle.ts).toBe("2026-12-12T11:00:00Z");
    expect(middle.x).toBe(DEFAULT_SPARKLINE_VIEWBOX_WIDTH / 2);
    expect(middle.y).toBeGreaterThan(last.y);
    expect(middle.y).toBeLessThan(first.y);

    expect(last.ts).toBe("2026-12-12T12:00:00Z");
    expect(last.x).toBe(
      DEFAULT_SPARKLINE_VIEWBOX_WIDTH - DEFAULT_SPARKLINE_PADDING_X,
    );
    expect(last.y).toBe(DEFAULT_SPARKLINE_PADDING_Y);

    expect(layout.pathD).toBe(
      `M ${first.x} ${first.y} L ${middle.x} ${middle.y} L ${last.x} ${last.y}`,
    );
  });

  it("handles 0-sample edge case cleanly", () => {
    const layout = computeSparklineLayout([]);

    expect(layout.points).toHaveLength(0);
    expect(layout.pathD).toBe("");
    expect(layout.minMs).toBeNull();
    expect(layout.maxMs).toBeNull();
    expect(layout.earliestMs).toBeNull();
    expect(layout.latestMs).toBeNull();
    expect(layout.isFlat).toBe(false);
  });

  it("handles 1-sample edge case by centering a single marker with empty path", () => {
    const layout = computeSparklineLayout([
      { ts: "2026-12-12T12:00:00Z", duration_ms: 2_500 },
    ]);

    expect(layout.points).toHaveLength(1);
    expect(layout.pathD).toBe("");
    expect(layout.isFlat).toBe(true);
    expect(layout.minMs).toBe(2_500);
    expect(layout.maxMs).toBe(2_500);
    expect(layout.latestMs).toBe(2_500);
    expect(layout.points[0]!.x).toBe(DEFAULT_SPARKLINE_VIEWBOX_WIDTH / 2);
    expect(layout.points[0]!.y).toBe(DEFAULT_SPARKLINE_VIEWBOX_HEIGHT / 2);
  });

  it("handles flat-duration series (including all zeros) without NaN or division by zero", () => {
    const layout = computeSparklineLayout([
      { ts: "2026-12-12T12:00:00Z", duration_ms: 0 },
      { ts: "2026-12-12T11:00:00Z", duration_ms: 0 },
      { ts: "2026-12-12T10:00:00Z", duration_ms: 0 },
    ]);

    expect(layout.points).toHaveLength(3);
    expect(layout.isFlat).toBe(true);
    expect(layout.minMs).toBe(0);
    expect(layout.maxMs).toBe(0);
    expect(layout.pathD).not.toContain("NaN");

    const midY = DEFAULT_SPARKLINE_VIEWBOX_HEIGHT / 2;
    for (const point of layout.points) {
      expect(Number.isFinite(point.x)).toBe(true);
      expect(point.y).toBe(midY);
    }
  });

  it("filters out negative and non-finite sample durations", () => {
    const layout = computeSparklineLayout([
      { ts: "2026-12-12T12:00:00Z", duration_ms: Number.NaN },
      { ts: "2026-12-12T11:00:00Z", duration_ms: -50 },
      { ts: "2026-12-12T10:00:00Z", duration_ms: 1_500 },
    ]);

    expect(layout.points).toHaveLength(1);
    expect(layout.latestMs).toBe(1_500);
  });
});

describe("TrendSparkline component", () => {
  it("renders strictly geometric SVG with zero inline styles and updates docked HTML readout on hover", () => {
    const { container } = render(
      <TrendSparkline
        samples={NEWEST_FIRST_SAMPLES}
        label="cargo test PR trend"
        tone="pr"
        seriesLabel="PR"
      />,
    );

    const svg = screen.getByRole("img", {
      name: /cargo test PR trend: 3 samples chronologically from 1\.0s to 4\.0s/,
    });
    expect(svg.tagName.toLowerCase()).toBe("svg");

    // Strictly geometric SVG: no <text> elements, only line/path/circle/title.
    expect(svg.querySelectorAll("text")).toHaveLength(0);
    expect(svg.querySelectorAll("line")).toHaveLength(1);
    expect(svg.querySelectorAll("path")).toHaveLength(1);
    expect(svg.querySelectorAll("circle")).toHaveLength(3);
    expect(svg.querySelectorAll("title")).toHaveLength(3);

    // Strict CSP invariant: zero inline styles anywhere.
    expect(container.querySelectorAll("[style]")).toHaveLength(0);

    // Default HTML readout shows latest, min-max range, and sample count.
    expect(screen.getByText("latest 4.0s")).toBeInTheDocument();
    expect(screen.getByText("1.0s–4.0s · n=3")).toBeInTheDocument();

    // Hovering the second chronological point (11:00, 2.0s, exit 1) updates the docked HTML readout.
    const circles = svg.querySelectorAll("circle");
    fireEvent.mouseEnter(circles[1]!);
    expect(screen.getByText("2.0s")).toBeInTheDocument();
    expect(screen.getByText("2026-12-12 11:00:00 UTC")).toBeInTheDocument();
    expect(screen.getByText("exit 1")).toBeInTheDocument();

    // Leaving the point restores the summary readout.
    fireEvent.mouseLeave(circles[1]!);
    expect(screen.getByText("latest 4.0s")).toBeInTheDocument();
  });

  it("renders empty placeholder without SVG when given 0 samples", () => {
    const { container } = render(
      <TrendSparkline
        samples={[]}
        label="empty trend"
        tone="main"
        seriesLabel="main"
      />,
    );

    expect(screen.getByText("No samples")).toBeInTheDocument();
    expect(container.querySelector("svg")).toBeNull();
    expect(container.querySelectorAll("[style]")).toHaveLength(0);
  });

  it("renders 1-sample and flat-duration sparklines cleanly without inline styles", () => {
    const single = render(
      <TrendSparkline
        samples={[{ ts: "2026-12-12T12:00:00Z", duration_ms: 850 }]}
        label="single trend"
      />,
    );
    expect(single.container.querySelectorAll("path")).toHaveLength(0);
    expect(single.container.querySelectorAll("circle")).toHaveLength(1);
    expect(single.container.querySelectorAll("[style]")).toHaveLength(0);
    expect(screen.getByText("1 sample")).toBeInTheDocument();
    single.unmount();

    const flat = render(
      <TrendSparkline
        samples={[
          { ts: "2026-12-12T12:00:00Z", duration_ms: 500 },
          { ts: "2026-12-12T11:00:00Z", duration_ms: 500 },
        ]}
        label="flat trend"
      />,
    );
    expect(flat.container.querySelectorAll("path")).toHaveLength(1);
    expect(flat.container.querySelectorAll("circle")).toHaveLength(2);
    expect(flat.container.querySelectorAll("[style]")).toHaveLength(0);
    expect(screen.getByText("flat · n=2")).toBeInTheDocument();
  });
});
