import { fireEvent, render, screen, within } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import {
  computeThroughputBarLayout,
  countUtcBuckets,
  DEFAULT_THROUGHPUT_VIEWBOX_WIDTH,
  floorUtcBucketMs,
  formatBucketIntervalUtc,
  formatThroughputRate,
  formatWindowScopeBadge,
  getDefaultThroughputBucket,
  MAX_THROUGHPUT_BUCKETS,
  resolveThroughputBucketState,
} from "./throughputGeometry";
import type {
  ThroughputBucket,
  ThroughputSeriesResponse,
} from "./throughputGeometry";
import { ThroughputBarChart } from "./ThroughputBarChart";

function makeBucket(
  start: string,
  end: string,
  autonomous: number,
  human: number,
  isPartial = false,
): ThroughputBucket {
  return {
    bucket_start: start,
    bucket_end: end,
    autonomous_merged_prs: autonomous,
    human_merged_prs: human,
    merged_prs: autonomous + human,
    is_partial: isPartial,
  };
}

function makeDailySeries(
  overrides: Partial<ThroughputSeriesResponse> = {},
): ThroughputSeriesResponse {
  const buckets: ThroughputBucket[] = [
    makeBucket("2026-12-08T00:00:00Z", "2026-12-09T00:00:00Z", 2, 1, true),
    makeBucket("2026-12-09T00:00:00Z", "2026-12-10T00:00:00Z", 0, 0, false),
    makeBucket("2026-12-10T00:00:00Z", "2026-12-11T00:00:00Z", 4, 2, false),
    makeBucket("2026-12-11T00:00:00Z", "2026-12-12T00:00:00Z", 3, 0, true),
  ];
  return {
    bucket: "day",
    from: "2026-12-08T12:00:00Z",
    to: "2026-12-11T12:00:00Z",
    total_merged_prs: 12,
    total_autonomous_merged_prs: 9,
    total_human_merged_prs: 3,
    rate_per_bucket: 4.3,
    autonomous_rate_per_bucket: 3.2,
    human_rate_per_bucket: 1.1,
    buckets,
    ...overrides,
  };
}

describe("throughputGeometry helpers", () => {
  it("selects deterministic default bucket units for presets and custom spans", () => {
    expect(
      getDefaultThroughputBucket({ window: "24h", from: null, to: null }),
    ).toBe("hour");
    expect(
      getDefaultThroughputBucket({ window: "7d", from: null, to: null }),
    ).toBe("day");
    expect(
      getDefaultThroughputBucket({ window: "30d", from: null, to: null }),
    ).toBe("day");

    // Custom <= 48h -> hour
    expect(
      getDefaultThroughputBucket({
        window: "custom",
        from: "2026-12-10T00:00:00Z",
        to: "2026-12-12T00:00:00Z",
      }),
    ).toBe("hour");

    // Custom > 48h and <= 45d -> day
    expect(
      getDefaultThroughputBucket({
        window: "custom",
        from: "2026-12-01T00:00:00Z",
        to: "2026-12-15T00:00:00Z",
      }),
    ).toBe("day");

    // Custom > 45d -> week
    expect(
      getDefaultThroughputBucket({
        window: "custom",
        from: "2026-10-01T00:00:00Z",
        to: "2026-12-15T00:00:00Z",
      }),
    ).toBe("week");
  });

  it("floors UTC week boundaries to ISO 8601 Monday 00:00:00Z and enforces the 366-bucket ceiling", () => {
    // 2026-12-13 is a Sunday; its ISO week Monday is 2026-12-07T00:00:00Z.
    const sundayMs = Date.parse("2026-12-13T18:45:00Z");
    expect(new Date(floorUtcBucketMs(sundayMs, "week")).toISOString()).toBe(
      "2026-12-07T00:00:00.000Z",
    );

    // Exactly 366 hourly buckets (15d + 5h = 365 steps + 1 = 366) -> allowed.
    expect(
      countUtcBuckets("2026-12-01T00:00:00Z", "2026-12-16T05:00:00Z", "hour"),
    ).toBe(MAX_THROUGHPUT_BUCKETS);
    const allowedState = resolveThroughputBucketState(
      {
        window: "custom",
        from: "2026-12-01T00:00:00Z",
        to: "2026-12-16T05:00:00Z",
      },
      "hour",
    );
    expect(allowedState.hourDisabled).toBe(false);
    expect(allowedState.effectiveBucket).toBe("hour");
    expect(allowedState.needsUrlClear).toBe(false);

    // 367 hourly buckets (15d + 6h) -> disabled and falls back to default ("day").
    expect(
      countUtcBuckets("2026-12-01T00:00:00Z", "2026-12-16T06:00:00Z", "hour"),
    ).toBe(MAX_THROUGHPUT_BUCKETS + 1);
    const overflowState = resolveThroughputBucketState(
      {
        window: "custom",
        from: "2026-12-01T00:00:00Z",
        to: "2026-12-16T06:00:00Z",
      },
      "hour",
    );
    expect(overflowState.hourDisabled).toBe(true);
    expect(overflowState.defaultBucket).toBe("day");
    expect(overflowState.effectiveBucket).toBe("day");
    expect(overflowState.needsUrlClear).toBe(true);

    // 30d preset disables hour and clears redundant ?bucket=day.
    const thirtyDayHour = resolveThroughputBucketState(
      { window: "30d", from: null, to: null },
      "hour",
    );
    expect(thirtyDayHour.hourDisabled).toBe(true);
    expect(thirtyDayHour.effectiveBucket).toBe("day");
    expect(thirtyDayHour.needsUrlClear).toBe(true);

    const thirtyDayDefault = resolveThroughputBucketState(
      { window: "30d", from: null, to: null },
      "day",
    );
    expect(thirtyDayDefault.effectiveBucket).toBe("day");
    expect(thirtyDayDefault.needsUrlClear).toBe(true);

    const thirtyDayWeek = resolveThroughputBucketState(
      { window: "30d", from: null, to: null },
      "week",
    );
    expect(thirtyDayWeek.effectiveBucket).toBe("week");
    expect(thirtyDayWeek.needsUrlClear).toBe(false);
  });

  it("formats window scope badges, delivery rates, and UTC intervals", () => {
    expect(
      formatWindowScopeBadge({ window: "24h", from: null, to: null }),
    ).toBe("Window · Last 24h");
    expect(formatWindowScopeBadge({ window: "7d", from: null, to: null })).toBe(
      "Window · Last 7d",
    );
    expect(
      formatWindowScopeBadge({ window: "30d", from: null, to: null }),
    ).toBe("Window · Last 30d");
    expect(
      formatWindowScopeBadge({
        window: "custom",
        from: "2026-12-01T00:00:00Z",
        to: "2026-12-05T00:00:00Z",
      }),
    ).toBe("Window · Custom range");

    expect(formatThroughputRate(4.26, "day")).toBe("4.3 PRs / day");
    expect(formatThroughputRate(0, "hour")).toBe("0.0 PRs / hour");
    expect(
      formatBucketIntervalUtc(
        "2026-12-13T14:00:00Z",
        "2026-12-13T15:00:00Z",
        "hour",
      ),
    ).toBe("2026-12-13 14:00–15:00 UTC");
    expect(
      formatBucketIntervalUtc(
        "2026-12-07T00:00:00Z",
        "2026-12-14T00:00:00Z",
        "week",
      ),
    ).toBe("2026-12-07 – 2026-12-14 UTC");
  });

  it("computes non-overlapping stacked vertical bar geometry across normal and 366-bucket series", () => {
    const series = makeDailySeries();
    const layout = computeThroughputBarLayout(series.buckets, "day");

    expect(layout.maxCount).toBe(6);
    expect(layout.yAxisMax).toBe(6);
    expect(layout.yAxisMid).toBe(3);
    expect(layout.bars).toHaveLength(4);
    expect(layout.xTicks).toEqual({
      start: "2026-12-08",
      mid: "2026-12-09",
      end: "2026-12-11",
    });

    // Autonomous sits on the baseline; human stacks cleanly on top.
    const mixedBar = layout.bars[2]!;
    expect(mixedBar.autonomous).toBe(4);
    expect(mixedBar.human).toBe(2);
    expect(mixedBar.autonomousY + mixedBar.autonomousHeight).toBeCloseTo(
      layout.baselineY,
      6,
    );
    expect(mixedBar.humanY + mixedBar.humanHeight).toBeCloseTo(
      mixedBar.autonomousY,
      6,
    );
    expect(mixedBar.humanY).toBeGreaterThanOrEqual(layout.paddingTop - 1e-6);

    // Zero bucket has zero segment heights.
    expect(layout.bars[1]!.autonomousHeight).toBe(0);
    expect(layout.bars[1]!.humanHeight).toBe(0);

    // 366-bucket high-density layout stays strictly non-overlapping within viewBoxWidth.
    const denseBuckets: ThroughputBucket[] = [];
    const baseMs = Date.parse("2026-12-01T00:00:00Z");
    for (let i = 0; i < MAX_THROUGHPUT_BUCKETS; i += 1) {
      denseBuckets.push(
        makeBucket(
          new Date(baseMs + i * 3_600_000).toISOString(),
          new Date(baseMs + (i + 1) * 3_600_000).toISOString(),
          i % 3,
          i % 5 === 0 ? 1 : 0,
        ),
      );
    }
    const denseLayout = computeThroughputBarLayout(denseBuckets, "hour");
    expect(denseLayout.bars).toHaveLength(MAX_THROUGHPUT_BUCKETS);
    for (let i = 0; i < denseLayout.bars.length; i += 1) {
      const bar = denseLayout.bars[i]!;
      expect(bar.barWidth).toBeGreaterThan(0);
      expect(bar.barX).toBeGreaterThanOrEqual(bar.slotX - 1e-6);
      expect(bar.barX + bar.barWidth).toBeLessThanOrEqual(
        bar.slotX + bar.slotWidth + 1e-6,
      );
    }
    const lastDense = denseLayout.bars[denseLayout.bars.length - 1]!;
    expect(lastDense.slotX + lastDense.slotWidth).toBeCloseTo(
      DEFAULT_THROUGHPUT_VIEWBOX_WIDTH,
      6,
    );
  });

  it("omits the midpoint grid line and tick for odd Y-axis maxima so bars never exceed a mislabeled midpoint line", () => {
    const oddBuckets: ThroughputBucket[] = [
      makeBucket("2026-12-10T00:00:00Z", "2026-12-11T00:00:00Z", 2, 0),
      makeBucket("2026-12-11T00:00:00Z", "2026-12-12T00:00:00Z", 2, 1),
      makeBucket("2026-12-12T00:00:00Z", "2026-12-13T00:00:00Z", 1, 0),
    ];

    const oddLayout = computeThroughputBarLayout(oddBuckets, "day");
    expect(oddLayout.maxCount).toBe(3);
    expect(oddLayout.yAxisMax).toBe(3);
    expect(oddLayout.yAxisMid).toBeNull();
    expect(oddLayout.gridLines).toEqual([
      { y: oddLayout.paddingTop, value: 3 },
      { y: oddLayout.baselineY, value: 0 },
    ]);

    // 2-PR bar occupies exact 2/3 of plotHeight while 3-PR bar reaches paddingTop.
    expect(oddLayout.bars[0]!.autonomousHeight).toBeCloseTo(
      (2 / 3) * oddLayout.plotHeight,
      6,
    );
    expect(oddLayout.bars[1]!.humanY).toBeCloseTo(oddLayout.paddingTop, 6);

    // Peak of 1 also omits midpoint; even peak of 4 includes exact midpoint 2 at 50%.
    const peakOneLayout = computeThroughputBarLayout([oddBuckets[2]!], "day");
    expect(peakOneLayout.yAxisMax).toBe(1);
    expect(peakOneLayout.yAxisMid).toBeNull();
    expect(peakOneLayout.gridLines).toHaveLength(2);

    const evenBuckets: ThroughputBucket[] = [
      makeBucket("2026-12-10T00:00:00Z", "2026-12-11T00:00:00Z", 2, 0),
      makeBucket("2026-12-11T00:00:00Z", "2026-12-12T00:00:00Z", 3, 1),
    ];
    const evenLayout = computeThroughputBarLayout(evenBuckets, "day");
    expect(evenLayout.yAxisMax).toBe(4);
    expect(evenLayout.yAxisMid).toBe(2);
    expect(evenLayout.gridLines).toEqual([
      { y: evenLayout.paddingTop, value: 4 },
      { y: evenLayout.paddingTop + evenLayout.plotHeight / 2, value: 2 },
      { y: evenLayout.baselineY, value: 0 },
    ]);
    // 2-PR bar top aligns exactly with the 50% midpoint grid line labeled 2.
    expect(evenLayout.bars[0]!.autonomousY).toBeCloseTo(
      evenLayout.paddingTop + evenLayout.plotHeight / 2,
      6,
    );
  });
});

describe("ThroughputBarChart component", () => {
  it("renders strict-CSP geometric SVG with zero inline styles, zero SVG text, headline rate, pills, axes, and companion table", () => {
    const { container } = render(
      <ThroughputBarChart series={makeDailySeries()} />,
    );

    expect(screen.getByTestId("throughput-headline-rate")).toHaveTextContent(
      "4.3 PRs / day",
    );
    expect(screen.getByTestId("throughput-total-merged")).toHaveTextContent(
      "12 merged PRs",
    );
    expect(screen.getByTestId("throughput-autonomous-pill")).toHaveTextContent(
      "9 autonomous",
    );
    expect(screen.getByTestId("throughput-human-pill")).toHaveTextContent(
      "3 human-merged",
    );

    const svg = screen.getByRole("group", {
      name: /Merged PR throughput stacked bar chart by day/,
    });
    expect(svg.tagName.toLowerCase()).toBe("svg");

    // Strict-CSP & geometric-SVG invariants: zero <text>, zero inline style attributes.
    expect(svg.querySelectorAll("text")).toHaveLength(0);
    expect(container.querySelectorAll("[style]")).toHaveLength(0);
    expect(svg.querySelectorAll("line").length).toBeGreaterThanOrEqual(2);
    expect(svg.querySelectorAll("title")).toHaveLength(4);

    // HTML/CSS Modules Y-axis and X-axis ticks.
    expect(screen.getByTestId("throughput-y-axis")).toHaveTextContent("630");
    const xAxis = screen.getByTestId("throughput-x-axis");
    expect(xAxis).toHaveTextContent("2026-12-08");
    expect(xAxis).toHaveTextContent("2026-12-09");
    expect(xAxis).toHaveTextContent("2026-12-11");

    // Expand accessible companion breakdown table and verify rows.
    const summary = screen.getByText(/Bucket breakdown table/);
    fireEvent.click(summary);
    const table = screen.getByRole("table", {
      name: "UTC day merge throughput breakdown",
    });
    const rows = within(table).getAllByRole("row");
    expect(rows).toHaveLength(5); // header + 4 buckets
    expect(rows[1]).toHaveTextContent("2026-12-08 UTC");
    expect(rows[1]).toHaveTextContent("Partial");
    expect(rows[3]).toHaveTextContent("2026-12-10 UTC");
    expect(rows[3]).toHaveTextContent("Full");
  });

  it("supports hover, click-pinning, and keyboard focus with partial-bucket notice in the docked inspector", () => {
    render(<ThroughputBarChart series={makeDailySeries()} />);

    const inspector = screen.getByTestId("throughput-inspector");
    expect(inspector).toHaveAttribute("aria-live", "polite");
    expect(inspector).toHaveTextContent("4 UTC day buckets");

    const bucket0 = screen.getByTestId("throughput-bucket-0");
    const bucket2 = screen.getByTestId("throughput-bucket-2");

    // Focus first (partial) bucket -> inspector updates with partial note.
    fireEvent.focus(bucket0);
    expect(inspector).toHaveTextContent("2026-12-08 UTC");
    expect(screen.getByTestId("throughput-partial-note")).toHaveTextContent(
      "Partial bucket (clipped by window bounds)",
    );
    expect(inspector).toHaveTextContent("Total 3");
    expect(inspector).toHaveTextContent("Autonomous 2");
    expect(inspector).toHaveTextContent("Human-merged 1");

    // Keyboard Enter pins bucket 0 so it stays visible after blur.
    fireEvent.keyDown(bucket0, { key: "Enter" });
    expect(bucket0).toHaveAttribute("aria-pressed", "true");
    fireEvent.blur(bucket0);
    expect(inspector).toHaveTextContent("2026-12-08 UTC");

    // Click bucket 2 transfers pin (non-partial bucket hides partial note).
    fireEvent.click(bucket2);
    expect(bucket0).toHaveAttribute("aria-pressed", "false");
    expect(bucket2).toHaveAttribute("aria-pressed", "true");
    expect(inspector).toHaveTextContent("2026-12-10 UTC");
    expect(inspector).toHaveTextContent("Total 6");
    expect(inspector).toHaveTextContent("Autonomous 4");
    expect(inspector).toHaveTextContent("Human-merged 2");
    expect(
      screen.queryByTestId("throughput-partial-note"),
    ).not.toBeInTheDocument();

    // Space unpins bucket 2 back to summary view.
    fireEvent.keyDown(bucket2, { key: " " });
    expect(bucket2).toHaveAttribute("aria-pressed", "false");
    expect(inspector).toHaveTextContent("4 UTC day buckets");

    // ArrowRight moves keyboard focus from bucket 0 to bucket 1.
    bucket0.focus();
    fireEvent.keyDown(bucket0, { key: "ArrowRight" });
    expect(document.activeElement).toBe(
      screen.getByTestId("throughput-bucket-1"),
    );
  });

  it("omits the HTML Y-axis midpoint label and SVG midpoint line when peak count is odd", () => {
    const oddSeries = makeDailySeries({
      total_merged_prs: 5,
      total_autonomous_merged_prs: 4,
      total_human_merged_prs: 1,
      rate_per_bucket: 1.7,
      buckets: [
        makeBucket("2026-12-10T00:00:00Z", "2026-12-11T00:00:00Z", 2, 0),
        makeBucket("2026-12-11T00:00:00Z", "2026-12-12T00:00:00Z", 2, 1),
      ],
    });
    const { container } = render(<ThroughputBarChart series={oddSeries} />);

    const yAxisSpans = screen
      .getByTestId("throughput-y-axis")
      .querySelectorAll("span");
    expect(Array.from(yAxisSpans).map((s) => s.textContent)).toEqual([
      "3",
      "0",
    ]);

    const svg = screen.getByRole("group", {
      name: /Merged PR throughput stacked bar chart by day/,
    });
    expect(svg.querySelectorAll("line")).toHaveLength(2);
    expect(container.querySelectorAll("[style]")).toHaveLength(0);
  });

  it("keeps the pinned UTC bucket identity across rolling series shifts and clears selection when the bucket expires", () => {
    const initialSeries: ThroughputSeriesResponse = {
      bucket: "hour",
      from: "2026-12-12T09:00:00Z",
      to: "2026-12-12T13:00:00Z",
      total_merged_prs: 10,
      total_autonomous_merged_prs: 7,
      total_human_merged_prs: 3,
      rate_per_bucket: 2.5,
      autonomous_rate_per_bucket: 1.8,
      human_rate_per_bucket: 0.7,
      buckets: [
        makeBucket("2026-12-12T09:00:00Z", "2026-12-12T10:00:00Z", 1, 0),
        makeBucket("2026-12-12T10:00:00Z", "2026-12-12T11:00:00Z", 3, 1),
        makeBucket("2026-12-12T11:00:00Z", "2026-12-12T12:00:00Z", 2, 1),
        makeBucket("2026-12-12T12:00:00Z", "2026-12-12T13:00:00Z", 1, 1),
      ],
    };

    const { rerender } = render(<ThroughputBarChart series={initialSeries} />);
    const inspector = screen.getByTestId("throughput-inspector");

    // Pin 10:00-11:00 UTC (currently at index 1).
    const bucket10Initial = screen.getByTestId("throughput-bucket-1");
    fireEvent.click(bucket10Initial);
    expect(bucket10Initial).toHaveAttribute("aria-pressed", "true");
    expect(inspector).toHaveTextContent("2026-12-12 10:00–11:00 UTC");
    expect(inspector).toHaveTextContent("Total 4");

    // Rolling refresh crosses an hour boundary: 09:00 drops out, 10:00 shifts to index 0.
    const shiftedSeries: ThroughputSeriesResponse = {
      ...initialSeries,
      from: "2026-12-12T10:00:00Z",
      to: "2026-12-12T14:00:00Z",
      buckets: [
        makeBucket("2026-12-12T10:00:00Z", "2026-12-12T11:00:00Z", 3, 1),
        makeBucket("2026-12-12T11:00:00Z", "2026-12-12T12:00:00Z", 2, 1),
        makeBucket("2026-12-12T12:00:00Z", "2026-12-12T13:00:00Z", 1, 1),
        makeBucket("2026-12-12T13:00:00Z", "2026-12-12T14:00:00Z", 2, 0),
      ],
    };
    rerender(<ThroughputBarChart series={shiftedSeries} />);

    // 10:00-11:00 UTC (now index 0) stays pinned; 11:00-12:00 UTC (now index 1) is NOT pinned.
    expect(screen.getByTestId("throughput-bucket-0")).toHaveAttribute(
      "aria-pressed",
      "true",
    );
    expect(screen.getByTestId("throughput-bucket-1")).toHaveAttribute(
      "aria-pressed",
      "false",
    );
    expect(inspector).toHaveTextContent("2026-12-12 10:00–11:00 UTC");
    expect(inspector).toHaveTextContent("Total 4");

    // Next rolling refresh drops 10:00-11:00 UTC entirely -> pin clears back to summary.
    const expiredSeries: ThroughputSeriesResponse = {
      ...initialSeries,
      from: "2026-12-12T11:00:00Z",
      to: "2026-12-12T15:00:00Z",
      buckets: [
        makeBucket("2026-12-12T11:00:00Z", "2026-12-12T12:00:00Z", 2, 1),
        makeBucket("2026-12-12T12:00:00Z", "2026-12-12T13:00:00Z", 1, 1),
        makeBucket("2026-12-12T13:00:00Z", "2026-12-12T14:00:00Z", 2, 0),
        makeBucket("2026-12-12T14:00:00Z", "2026-12-12T15:00:00Z", 1, 0),
      ],
    };
    rerender(<ThroughputBarChart series={expiredSeries} />);

    for (let i = 0; i < 4; i += 1) {
      expect(screen.getByTestId(`throughput-bucket-${i}`)).toHaveAttribute(
        "aria-pressed",
        "false",
      );
    }
    expect(inspector).toHaveTextContent("4 UTC hour buckets");

    // Even if 10:00 reappears later, the expired pin stays cleared.
    rerender(<ThroughputBarChart series={initialSeries} />);
    expect(screen.getByTestId("throughput-bucket-1")).toHaveAttribute(
      "aria-pressed",
      "false",
    );
    expect(inspector).toHaveTextContent("4 UTC hour buckets");
  });

  it("renders headline 0.0 rate and an accessible empty notice when total merged PRs is zero", () => {
    const emptySeries = makeDailySeries({
      total_merged_prs: 0,
      total_autonomous_merged_prs: 0,
      total_human_merged_prs: 0,
      rate_per_bucket: 0,
      autonomous_rate_per_bucket: 0,
      human_rate_per_bucket: 0,
      buckets: [
        makeBucket("2026-12-10T00:00:00Z", "2026-12-11T00:00:00Z", 0, 0),
      ],
    });
    const { container } = render(<ThroughputBarChart series={emptySeries} />);

    expect(screen.getByTestId("throughput-headline-rate")).toHaveTextContent(
      "0.0 PRs / day",
    );
    expect(screen.getByTestId("throughput-autonomous-pill")).toHaveTextContent(
      "0 autonomous",
    );
    expect(screen.getByTestId("throughput-human-pill")).toHaveTextContent(
      "0 human-merged",
    );
    expect(
      screen.getByText("No merged pull requests in this window"),
    ).toBeInTheDocument();
    expect(container.querySelector("svg")).toBeNull();
    expect(container.querySelectorAll("[style]")).toHaveLength(0);
  });
});
