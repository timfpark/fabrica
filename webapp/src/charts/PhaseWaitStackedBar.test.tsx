import { fireEvent, render, screen } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import {
  computeDistributionTotalMs,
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
    first_pass_active_agent_execution_ms: dist(null),
    first_pass_remote_ci_wait_ms: dist(null),
    first_pass_peer_review_queue_wait_ms: dist(null),
    rework_active_agent_execution_ms: dist(null),
    rework_remote_ci_wait_ms: dist(null),
    rework_peer_review_queue_wait_ms: dist(null),
    human_wait_ms: dist(null),
    unattributed_gap_ms: dist(null),
    rework_ms: dist(null),
  };
}

/**
 * Exact Option A 8-bucket additive breakdown summing to 1_000_000ms mean Lead Time:
 * - triage (60k) + backlog (120k)
 * - first-pass execution (200k) + first-pass CI (130k) + first-pass review (190k)
 * - rework (200k = exec 100k + CI 50k + review 50k)
 * - human (90k) + unattributed (10k)
 * Raw totals: execution=300k, CI=180k, review=240k (never double-counted).
 */
function makeFullBreakdown(): PhaseBreakdownSummary {
  return {
    pre_claim_triage_wait_ms: dist(60_000),
    pre_claim_backlog_wait_ms: dist(120_000),
    active_agent_execution_ms: dist(300_000),
    remote_ci_wait_ms: dist(180_000),
    peer_review_queue_wait_ms: dist(240_000),
    first_pass_active_agent_execution_ms: dist(200_000),
    first_pass_remote_ci_wait_ms: dist(130_000),
    first_pass_peer_review_queue_wait_ms: dist(190_000),
    rework_ms: dist(200_000),
    rework_active_agent_execution_ms: dist(100_000),
    rework_remote_ci_wait_ms: dist(50_000),
    rework_peer_review_queue_wait_ms: dist(50_000),
    human_wait_ms: dist(90_000),
    unattributed_gap_ms: dist(10_000),
  };
}

describe("computePhaseWaitBarLayout", () => {
  it("computes contiguous 8-bucket Option A geometry summing to 100% of Lead Time with zero double-counting", () => {
    const breakdown = makeFullBreakdown();
    const layout = computePhaseWaitBarLayout(breakdown);

    expect(PHASE_WAIT_BUCKETS).toHaveLength(8);
    expect(layout.totalMeanMs).toBe(1_000_000);
    expect(layout.totalCumulativeMs).toBe(5_000_000);
    expect(layout.sampledCount).toBe(5);
    expect(layout.segments).toHaveLength(8);
    expect(computeDistributionTotalMs(breakdown.rework_ms)).toBe(1_000_000);
    expect(computeDistributionTotalMs(dist(null))).toBeNull();

    // Rework sub-attribution mirrors exact backend rework_*_ms distributions.
    expect(layout.reworkSubAttribution.execution.mean_ms).toBe(100_000);
    expect(layout.reworkSubAttribution.ci.mean_ms).toBe(50_000);
    expect(layout.reworkSubAttribution.reviewQueue.mean_ms).toBe(50_000);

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
    const layout = computePhaseWaitBarLayout(makeEmptyBreakdown());

    expect(layout.attributionStatus).toBe("empty");
    expect(layout.totalMeanMs).toBe(0);
    expect(layout.segments).toHaveLength(0);
    expect(layout.buckets).toHaveLength(8);
    for (const bucket of layout.buckets) {
      expect(bucket.share).toBe(0);
    }
  });

  it("handles single-bucket breakdown by spanning full viewBoxWidth", () => {
    const breakdown: PhaseBreakdownSummary = {
      ...makeEmptyBreakdown(),
      active_agent_execution_ms: dist(240_000),
      first_pass_active_agent_execution_ms: dist(240_000),
    };
    const layout = computePhaseWaitBarLayout(breakdown);

    expect(layout.attributionStatus).toBe("ready");
    expect(layout.totalMeanMs).toBe(240_000);
    expect(layout.segments).toHaveLength(1);
    expect(layout.segments[0]!.bucket).toBe(
      "first_pass_active_agent_execution",
    );
    expect(layout.segments[0]!.x).toBe(0);
    expect(layout.segments[0]!.width).toBe(DEFAULT_PHASE_BAR_VIEWBOX_WIDTH);
    expect(layout.segments[0]!.share).toBe(1);
  });

  it("clamps tiny positive buckets to minSegmentWidth without overlapping or overflowing", () => {
    const breakdown: PhaseBreakdownSummary = {
      ...makeEmptyBreakdown(),
      pre_claim_triage_wait_ms: dist(1),
      active_agent_execution_ms: dist(10_000_000),
      first_pass_active_agent_execution_ms: dist(10_000_000),
      unattributed_gap_ms: dist(2),
    };
    const layout = computePhaseWaitBarLayout(breakdown, {
      viewBoxWidth: 640,
      minSegmentWidth: 10,
    });

    expect(layout.attributionStatus).toBe("ready");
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

  it.each([
    {
      name: "default minimum",
      options: {},
      smallMs: 7_000,
      humanMs: 8_200,
      gapMs: 596_800,
      widthByMean: new Map([
        [7_000, 8],
        [8_200, (8_200 / 605_000) * 600],
        [596_800, (596_800 / 605_000) * 600],
      ]),
    },
    {
      name: "80-unit minimum",
      options: { viewBoxWidth: 640, minSegmentWidth: 80 },
      smallMs: 79,
      humanMs: 166,
      gapMs: 79,
      widthByMean: new Map([
        [79, 80],
        [166, 160],
      ]),
    },
  ])(
    "preserves proportional widths regardless of bucket order with the $name",
    ({ options, smallMs, humanMs, gapMs, widthByMean }) => {
      const breakdown: PhaseBreakdownSummary = {
        pre_claim_triage_wait_ms: dist(smallMs),
        pre_claim_backlog_wait_ms: dist(smallMs),
        active_agent_execution_ms: dist(smallMs),
        remote_ci_wait_ms: dist(smallMs),
        peer_review_queue_wait_ms: dist(smallMs),
        rework_ms: dist(null),
        human_wait_ms: dist(humanMs),
        unattributed_gap_ms: dist(gapMs),
      };
      const swapped = {
        ...breakdown,
        pre_claim_triage_wait_ms: breakdown.human_wait_ms,
        human_wait_ms: breakdown.pre_claim_triage_wait_ms,
      };

      for (const input of [breakdown, swapped]) {
        const { segments } = computePhaseWaitBarLayout(input, options);
        expect(segments).toHaveLength(7);
        let expectedX = 0;
        for (const segment of segments) {
          expect(segment.x).toBe(expectedX);
          expect(segment.width).toBeCloseTo(
            widthByMean.get(segment.meanMs)!,
            6,
          );
          expectedX += segment.width;
        }
        expect(expectedX).toBe(640);
      }
    },
  );

  it("marks historical unresolved rework attribution and missing first-pass fields as incomplete instead of double-counting", () => {
    // Historical pre-migration rows: 2 merged issues with 12,600,000ms combined Lead Time
    // and 300,000ms unresolved rework (zero rework_*_ms subtotals, un-subtracted first-pass fields).
    const historicalUnresolved: PhaseBreakdownSummary = {
      pre_claim_triage_wait_ms: dist(750_000, { count: 2 }),
      pre_claim_backlog_wait_ms: dist(1_050_000, { count: 2 }),
      active_agent_execution_ms: dist(1_170_000, { count: 2 }),
      remote_ci_wait_ms: dist(570_000, { count: 2 }),
      peer_review_queue_wait_ms: dist(450_000, { count: 2 }),
      first_pass_active_agent_execution_ms: dist(1_170_000, { count: 2 }),
      first_pass_remote_ci_wait_ms: dist(570_000, { count: 2 }),
      first_pass_peer_review_queue_wait_ms: dist(450_000, { count: 2 }),
      rework_ms: dist(150_000, { count: 2 }),
      rework_active_agent_execution_ms: dist(0, { count: 2 }),
      rework_remote_ci_wait_ms: dist(0, { count: 2 }),
      rework_peer_review_queue_wait_ms: dist(0, { count: 2 }),
      human_wait_ms: dist(1_500_000, { count: 2 }),
      unattributed_gap_ms: dist(810_000, { count: 2 }),
    };

    const unresolvedLayout = computePhaseWaitBarLayout(historicalUnresolved);
    expect(unresolvedLayout.attributionStatus).toBe("incomplete");
    expect(unresolvedLayout.totalMeanMs).toBe(0);
    expect(unresolvedLayout.totalCumulativeMs).toBe(0);
    expect(unresolvedLayout.sampledCount).toBe(2);
    expect(unresolvedLayout.segments).toHaveLength(0);

    // Positive rework with omitted optional first_pass_* fields must also be rejected
    // rather than silently discarding execution/wait time.
    const missingFirstPass: PhaseBreakdownSummary = {
      pre_claim_triage_wait_ms: dist(60_000),
      pre_claim_backlog_wait_ms: dist(120_000),
      active_agent_execution_ms: dist(300_000),
      remote_ci_wait_ms: dist(180_000),
      peer_review_queue_wait_ms: dist(240_000),
      rework_ms: dist(200_000),
      rework_active_agent_execution_ms: dist(100_000),
      rework_remote_ci_wait_ms: dist(50_000),
      rework_peer_review_queue_wait_ms: dist(50_000),
      human_wait_ms: dist(90_000),
      unattributed_gap_ms: dist(10_000),
    };

    const missingLayout = computePhaseWaitBarLayout(missingFirstPass);
    expect(missingLayout.attributionStatus).toBe("incomplete");
    expect(missingLayout.totalMeanMs).toBe(0);
    expect(missingLayout.segments).toHaveLength(0);
  });
});

describe("PhaseWaitStackedBar component", () => {
  it("renders strictly geometric 8-bucket SVG with zero inline styles, HTML legend, companion table, and no retired callouts", () => {
    const { container } = render(
      <PhaseWaitStackedBar breakdown={makeFullBreakdown()} />,
    );

    const svg = screen.getByRole("img", {
      name: /8-bucket additive mean phase-wait breakdown/,
    });
    expect(svg.tagName.toLowerCase()).toBe("svg");

    // Strictly geometric SVG: rects, lines, and native titles only — no <text> elements.
    expect(svg.querySelectorAll("text")).toHaveLength(0);
    // 1 background track + 8 segment rects.
    expect(svg.querySelectorAll("rect")).toHaveLength(9);
    expect(svg.querySelectorAll("title")).toHaveLength(8);
    expect(svg.querySelectorAll("line")).toHaveLength(7);

    // Strict CSP invariant: zero inline style attributes anywhere.
    expect(container.querySelectorAll("[style]")).toHaveLength(0);

    // Legend renders all 8 additive buckets.
    const legendButtons = screen
      .getByRole("list", { name: "Phase-wait legend" })
      .querySelectorAll("button");
    expect(legendButtons).toHaveLength(8);

    // Companion table renders all 8 Option A buckets.
    expect(
      screen.getByRole("table", {
        name: "8-bucket wall-clock phase-wait distributions",
      }),
    ).toBeInTheDocument();
    expect(
      screen.getByRole("columnheader", { name: "Mean / issue" }),
    ).toBeInTheDocument();
    expect(
      screen.getByRole("columnheader", { name: "Total" }),
    ).toBeInTheDocument();
    expect(screen.getAllByText("First-pass Execution").length).toBeGreaterThan(
      0,
    );
    expect(
      screen.getAllByText("First-pass Review Queue").length,
    ).toBeGreaterThan(0);
    expect(screen.getAllByText("Rework").length).toBeGreaterThan(0);

    // Both retired callouts are absent.
    expect(screen.queryByTestId("rework-callout")).not.toBeInTheDocument();
    expect(screen.queryByTestId("active-work-callout")).not.toBeInTheDocument();
    expect(
      screen.queryByText(/Rework time \(orthogonal to stacked bar\)/),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByText(/Active & escalated in-flight work/),
    ).not.toBeInTheDocument();
  });

  it("shows all-pass means on execution hover and keyboard focus without changing the additive breakdown", () => {
    const baseline = makeFullBreakdown();
    const breakdown = {
      ...baseline,
      copilot_llm_ms: dist(225_000, { count: 3 }),
      local_checks_ms: dist(42_500, { count: 2 }),
    };
    expect(computePhaseWaitBarLayout(breakdown)).toEqual(
      computePhaseWaitBarLayout(baseline),
    );

    const { container } = render(<PhaseWaitStackedBar breakdown={breakdown} />);
    const inspector = screen.getByTestId("phase-wait-inspector");
    const execution = screen.getByRole("button", {
      name: /First-pass Execution/,
    });
    const label = "All passes (includes rework)";
    expect(inspector).not.toHaveTextContent(label);

    fireEvent.mouseEnter(execution);
    expect(inspector).toHaveTextContent("Mean 3m 20s (20.0%)");
    expect(inspector).toHaveTextContent("Total 16m 40s");
    expect(inspector).toHaveTextContent(label);
    expect(inspector).toHaveTextContent("Copilot LLM 3m 45s (n=3)");
    expect(inspector).toHaveTextContent("Local checks 42.5s (n=2)");
    expect(container.querySelector("svg text, [style]")).toBeNull();
    fireEvent.mouseLeave(execution);
    expect(inspector).not.toHaveTextContent(label);
    expect(inspector).toHaveTextContent("Mean 16m 40s");
    expect(inspector).toHaveTextContent("Total 1h 23m");

    fireEvent.focus(execution);
    expect(inspector).toHaveTextContent(label);
    expect(inspector).toHaveTextContent("Copilot LLM 3m 45s");
    expect(inspector).toHaveTextContent("Local checks 42.5s");
    fireEvent.blur(execution);
    fireEvent.focus(screen.getByRole("button", { name: /Rework/ }));
    expect(inspector).not.toHaveTextContent(label);
    expect(inspector).toHaveTextContent("Execution 1m 40s");
  });

  it("distinguishes missing and empty diagnostics from a measured zero", () => {
    const baseline = makeFullBreakdown();
    const { rerender } = render(<PhaseWaitStackedBar breakdown={baseline} />);
    fireEvent.click(
      screen.getByRole("button", { name: /First-pass Execution/ }),
    );
    const inspector = screen.getByTestId("phase-wait-inspector");
    expect(inspector).toHaveTextContent("Copilot LLM unavailable");
    expect(inspector).toHaveTextContent("Local checks unavailable");

    rerender(
      <PhaseWaitStackedBar
        breakdown={{
          ...baseline,
          copilot_llm_ms: dist(0),
          local_checks_ms: dist(0, { count: 1 }),
        }}
      />,
    );
    expect(inspector).toHaveTextContent("Copilot LLM unavailable");
    expect(inspector).toHaveTextContent("Local checks 0ms (n=1)");
  });

  it("displays Rework sub-attribution (Execution / CI / Review queue) in the inspector when Rework is hovered or pinned", () => {
    render(<PhaseWaitStackedBar breakdown={makeFullBreakdown()} />);

    const inspector = screen.getByTestId("phase-wait-inspector");
    expect(inspector).toHaveTextContent(
      /Per-issue additive mean across 8 phase buckets/,
    );
    expect(inspector).toHaveTextContent("Mean 16m 40s");
    expect(inspector).toHaveTextContent("Total 1h 23m");

    const reworkButton = screen.getByRole("button", { name: /Rework/ });
    fireEvent.click(reworkButton);

    expect(reworkButton).toHaveAttribute("aria-pressed", "true");
    expect(inspector).toHaveTextContent("Rework");
    expect(inspector).toHaveTextContent("Mean 3m 20s (20.0%)");
    expect(inspector).toHaveTextContent("Total 16m 40s");

    const sub = screen.getByTestId("phase-wait-rework-subattribution");
    expect(sub).toHaveTextContent("Execution 1m 40s");
    expect(sub).toHaveTextContent("CI 50.0s");
    expect(sub).toHaveTextContent("Review queue 50.0s");

    // Interactive legend must precede the expandable inspector so hovering Rework
    // does not shift legend buttons downward out from under the pointer.
    const legend = screen.getByRole("list", { name: "Phase-wait legend" });
    expect(
      legend.compareDocumentPosition(inspector) &
        Node.DOCUMENT_POSITION_FOLLOWING,
    ).toBe(Node.DOCUMENT_POSITION_FOLLOWING);

    // Switching to a non-rework bucket hides rework sub-attribution.
    const ciButton = screen.getByRole("button", {
      name: /First-pass CI Wait/,
    });
    fireEvent.click(ciButton);
    expect(ciButton).toHaveAttribute("aria-pressed", "true");
    expect(reworkButton).toHaveAttribute("aria-pressed", "false");
    expect(inspector).toHaveTextContent("First-pass CI Wait");
    expect(inspector).toHaveTextContent("Mean 2m 10s (13.0%)");
    expect(
      screen.queryByTestId("phase-wait-rework-subattribution"),
    ).not.toBeInTheDocument();

    // Clicking again unpins back to total view.
    fireEvent.click(ciButton);
    expect(ciButton).toHaveAttribute("aria-pressed", "false");
    expect(inspector).toHaveTextContent(
      /Per-issue additive mean across 8 phase buckets/,
    );
  });

  it("pins, switches, and unpins buckets in the docked inspector when SVG segments are clicked", () => {
    const { container } = render(
      <PhaseWaitStackedBar breakdown={makeFullBreakdown()} />,
    );

    const svg = screen.getByRole("img", {
      name: /8-bucket additive mean phase-wait breakdown/,
    });
    const inspector = screen.getByTestId("phase-wait-inspector");

    const findSegmentRect = (labelPrefix: string): SVGRectElement => {
      const match = Array.from(svg.querySelectorAll("rect")).find((rect) =>
        rect.querySelector("title")?.textContent?.startsWith(labelPrefix),
      );
      expect(match).toBeDefined();
      return match!;
    };

    const reworkSegment = findSegmentRect("Rework:");
    const reviewSegment = findSegmentRect("First-pass Review Queue:");
    const reworkButton = screen.getByRole("button", { name: /Rework/ });
    const reviewButton = screen.getByRole("button", {
      name: /First-pass Review Queue/,
    });

    // Hovering and clicking Rework SVG segment pins it and shows sub-attribution.
    fireEvent.mouseEnter(reworkSegment);
    fireEvent.click(reworkSegment);
    fireEvent.mouseLeave(reworkSegment);

    expect(reworkButton).toHaveAttribute("aria-pressed", "true");
    expect(reviewButton).toHaveAttribute("aria-pressed", "false");
    expect(inspector).toHaveTextContent("Mean 3m 20s (20.0%)");
    expect(
      screen.getByTestId("phase-wait-rework-subattribution"),
    ).toHaveTextContent("Execution 1m 40s");

    // Clicking another SVG segment transfers the pin.
    fireEvent.click(reviewSegment);
    expect(reworkButton).toHaveAttribute("aria-pressed", "false");
    expect(reviewButton).toHaveAttribute("aria-pressed", "true");
    expect(inspector).toHaveTextContent("First-pass Review Queue");
    expect(inspector).toHaveTextContent("Mean 3m 10s (19.0%)");

    // Clicking the pinned SVG segment again unpins back to aggregate summary.
    fireEvent.click(reviewSegment);
    expect(reviewButton).toHaveAttribute("aria-pressed", "false");
    expect(inspector).toHaveTextContent(
      /Per-issue additive mean across 8 phase buckets/,
    );
    expect(container.querySelectorAll("[style]")).toHaveLength(0);
  });

  it("retains the pre-telemetry exclusion transparency note (#241)", () => {
    const { container } = render(
      <PhaseWaitStackedBar breakdown={makeFullBreakdown()} mergedPrs={9} />,
    );

    const scopeBanner = screen.getByTestId("phase-wait-scope");
    expect(scopeBanner).toHaveTextContent(
      /Per-issue means over 5 of 9 merged issues with reconciled phase telemetry \(4 pre-telemetry excluded to prevent zero-dilution\)/,
    );
    expect(scopeBanner).toHaveTextContent(/Cumulative tracked time: 1h 23m/);
    expect(screen.queryByTestId("active-work-callout")).not.toBeInTheDocument();
    expect(container.querySelectorAll("[style]")).toHaveLength(0);
  });

  it("renders an explicit unavailable notice instead of inflated totals for unresolved historical rework attribution", () => {
    const historicalUnresolved: PhaseBreakdownSummary = {
      pre_claim_triage_wait_ms: dist(750_000, { count: 2 }),
      pre_claim_backlog_wait_ms: dist(1_050_000, { count: 2 }),
      active_agent_execution_ms: dist(1_170_000, { count: 2 }),
      remote_ci_wait_ms: dist(570_000, { count: 2 }),
      peer_review_queue_wait_ms: dist(450_000, { count: 2 }),
      first_pass_active_agent_execution_ms: dist(1_170_000, { count: 2 }),
      first_pass_remote_ci_wait_ms: dist(570_000, { count: 2 }),
      first_pass_peer_review_queue_wait_ms: dist(450_000, { count: 2 }),
      rework_ms: dist(150_000, { count: 2 }),
      rework_active_agent_execution_ms: dist(0, { count: 2 }),
      rework_remote_ci_wait_ms: dist(0, { count: 2 }),
      rework_peer_review_queue_wait_ms: dist(0, { count: 2 }),
      human_wait_ms: dist(1_500_000, { count: 2 }),
      unattributed_gap_ms: dist(810_000, { count: 2 }),
    };

    const { container } = render(
      <PhaseWaitStackedBar breakdown={historicalUnresolved} mergedPrs={2} />,
    );

    const scopeBanner = screen.getByTestId("phase-wait-scope");
    expect(scopeBanner).toHaveTextContent(
      "Sampled 2 merged issues with reconciled phase telemetry.",
    );
    expect(scopeBanner).not.toHaveTextContent(/Cumulative tracked time/);

    const notice = screen.getByTestId("phase-wait-incomplete-attribution");
    expect(notice).toBeInTheDocument();
    expect(
      screen.getByText("Additive phase-wait attribution unavailable"),
    ).toBeInTheDocument();
    expect(notice).toHaveTextContent(
      /Phase telemetry in this scope includes unresolved or incomplete rework sub-attribution, so the 8-bucket additive breakdown is hidden to prevent double-counting\./,
    );
    expect(notice).not.toHaveTextContent(/2 merged issues/);
    expect(container.querySelector("svg")).toBeNull();
    expect(screen.queryByRole("table")).not.toBeInTheDocument();
    expect(container.querySelectorAll("[style]")).toHaveLength(0);
  });

  it("preserves the pre-telemetry exclusion note and cohort-level wording for a mixed cohort of valid, unresolved, and pre-telemetry issues", () => {
    // 12 merged issues total: 2 pre-telemetry (excluded) + 10 sampled issues
    // (9 valid Option A issues + 1 historical issue with unresolved rework).
    const mixedCohortBreakdown: PhaseBreakdownSummary = {
      pre_claim_triage_wait_ms: dist(60_000, { count: 10 }),
      pre_claim_backlog_wait_ms: dist(120_000, { count: 10 }),
      active_agent_execution_ms: dist(300_000, { count: 10 }),
      remote_ci_wait_ms: dist(180_000, { count: 10 }),
      peer_review_queue_wait_ms: dist(240_000, { count: 10 }),
      first_pass_active_agent_execution_ms: dist(210_000, { count: 10 }),
      first_pass_remote_ci_wait_ms: dist(135_000, { count: 10 }),
      first_pass_peer_review_queue_wait_ms: dist(195_000, { count: 10 }),
      rework_ms: dist(200_000, { count: 10 }),
      rework_active_agent_execution_ms: dist(90_000, { count: 10 }),
      rework_remote_ci_wait_ms: dist(45_000, { count: 10 }),
      rework_peer_review_queue_wait_ms: dist(45_000, { count: 10 }),
      human_wait_ms: dist(90_000, { count: 10 }),
      unattributed_gap_ms: dist(10_000, { count: 10 }),
    };

    const { container } = render(
      <PhaseWaitStackedBar breakdown={mixedCohortBreakdown} mergedPrs={12} />,
    );

    const scopeBanner = screen.getByTestId("phase-wait-scope");
    expect(scopeBanner).toHaveTextContent(
      "Sampled 10 of 12 merged issues with reconciled phase telemetry (2 pre-telemetry excluded to prevent zero-dilution).",
    );
    expect(scopeBanner).not.toHaveTextContent(/Cumulative tracked time/);

    const notice = screen.getByTestId("phase-wait-incomplete-attribution");
    expect(
      screen.getByText("Additive phase-wait attribution unavailable"),
    ).toBeInTheDocument();
    expect(notice).toHaveTextContent(
      /Phase telemetry in this scope includes unresolved or incomplete rework sub-attribution, so the 8-bucket additive breakdown is hidden to prevent double-counting\./,
    );
    // Must not claim all 10 sampled issues (or all 12 merged issues) are unresolved.
    expect(notice).not.toHaveTextContent(/\b10\b/);
    expect(notice).not.toHaveTextContent(/\b12\b/);
    expect(container.querySelector("svg")).toBeNull();
    expect(screen.queryByRole("table")).not.toBeInTheDocument();
    expect(container.querySelectorAll("[style]")).toHaveLength(0);
  });

  it("renders an accessible empty notice when total additive mean is zero and notes excluded pre-telemetry merges", () => {
    const { container } = render(
      <PhaseWaitStackedBar breakdown={makeEmptyBreakdown()} mergedPrs={4} />,
    );

    expect(
      screen.getByText("No phase-wait breakdown recorded"),
    ).toBeInTheDocument();
    expect(
      screen.getByText(
        /None of the 4 merged issues in this scope and time window have reconciled post-claim phase telemetry/,
      ),
    ).toBeInTheDocument();
    expect(container.querySelector("svg")).toBeNull();
    expect(container.querySelectorAll("[style]")).toHaveLength(0);
  });
});
