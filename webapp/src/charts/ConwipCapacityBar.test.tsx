import { render, screen, within } from "@testing-library/react";
import { MemoryRouter } from "react-router";
import { describe, expect, it } from "vitest";
import {
  buildConwipDisplayPlan,
  buildConwipLinks,
  computeConwipBarLayout,
  DEFAULT_CONWIP_BAR_VIEWBOX_WIDTH,
  DEFAULT_CONWIP_MIN_SEGMENT_WIDTH,
  formatConwipAriaLabel,
} from "./conwipGeometry";
import type {
  ConwipCapacitySummary,
  ConwipGaugeInput,
  RepoConwipCapacity,
} from "./conwipGeometry";
import { ConwipCapacityBar } from "./ConwipCapacityBar";

function makeRepoCapacity(
  overrides: Partial<RepoConwipCapacity> = {},
): RepoConwipCapacity {
  return {
    repo: "timfpark/fabrica",
    active_conwip: 3,
    in_flight_count: 2,
    awaiting_human_merge_count: 1,
    escalated_count: 1,
    max_active_backlog_items: 5,
    cap_conflict: false,
    over_capacity: false,
    ...overrides,
  };
}

function makeSummary(
  overrides: Partial<ConwipCapacitySummary> = {},
): ConwipCapacitySummary {
  const repos = overrides.repos ?? [
    makeRepoCapacity({
      repo: "octo/demo",
      active_conwip: 1,
      in_flight_count: 1,
      awaiting_human_merge_count: 0,
      escalated_count: 0,
      max_active_backlog_items: 3,
    }),
    makeRepoCapacity({
      repo: "timfpark/fabrica",
      active_conwip: 3,
      in_flight_count: 2,
      awaiting_human_merge_count: 1,
      escalated_count: 2,
      max_active_backlog_items: 5,
    }),
  ];
  return {
    active_conwip: 4,
    in_flight_count: 3,
    awaiting_human_merge_count: 1,
    escalated_count: 2,
    max_active_backlog_items: 8,
    repos_with_cap: 2,
    repos_total: 2,
    over_capacity: false,
    repos,
    ...overrides,
  };
}

function makeInput(
  overrides: Partial<ConwipGaugeInput> = {},
): ConwipGaugeInput {
  return {
    activeConwip: 3,
    inFlightCount: 2,
    awaitingHumanMergeCount: 1,
    escalatedCount: 1,
    maxActiveBacklogItems: 6,
    overCapacity: false,
    capConflict: false,
    ...overrides,
  };
}

describe("conwipGeometry helpers", () => {
  it("computes normal proportional segments for In Flight, Held by Human Merge, and Free capacity", () => {
    const layout = computeConwipBarLayout(makeInput());

    expect(layout.cap).toBe(6);
    expect(layout.freeCapacity).toBe(3);
    expect(layout.overCapacity).toBe(false);
    expect(layout.overCapDelta).toBe(0);
    expect(layout.summaryReadout).toBe("3 / 6");
    expect(layout.utilizationPercentLabel).toBe("50%");

    expect(layout.segments.map((s) => s.kind)).toEqual([
      "in_flight",
      "awaiting_human_merge",
      "free",
    ]);
    const totalWidth = layout.segments.reduce((acc, s) => acc + s.width, 0);
    expect(totalWidth).toBeCloseTo(DEFAULT_CONWIP_BAR_VIEWBOX_WIDTH, 4);
    expect(layout.segments[0]!.x).toBe(0);
    expect(layout.segments[1]!.x).toBeCloseTo(layout.segments[0]!.width, 4);
    expect(layout.segments[2]!.x).toBeCloseTo(
      layout.segments[0]!.width + layout.segments[1]!.width,
      4,
    );
  });

  it("clamps tiny non-zero segments to minimum visible width without overflowing viewBoxWidth", () => {
    const layout = computeConwipBarLayout(
      makeInput({
        activeConwip: 2,
        inFlightCount: 1,
        awaitingHumanMergeCount: 1,
        maxActiveBacklogItems: 500,
      }),
    );

    expect(layout.segments).toHaveLength(3);
    expect(layout.segments[0]!.width).toBeGreaterThanOrEqual(
      DEFAULT_CONWIP_MIN_SEGMENT_WIDTH,
    );
    expect(layout.segments[1]!.width).toBeGreaterThanOrEqual(
      DEFAULT_CONWIP_MIN_SEGMENT_WIDTH,
    );
    const totalWidth = layout.segments.reduce((acc, s) => acc + s.width, 0);
    expect(totalWidth).toBeCloseTo(DEFAULT_CONWIP_BAR_VIEWBOX_WIDTH, 4);
  });

  it("handles over_capacity by filling bar to 100% proportionally without a free segment and formatting +N over cap", () => {
    const layout = computeConwipBarLayout(
      makeInput({
        activeConwip: 5,
        inFlightCount: 3,
        awaitingHumanMergeCount: 2,
        maxActiveBacklogItems: 3,
        overCapacity: true,
      }),
    );

    expect(layout.overCapacity).toBe(true);
    expect(layout.overCapDelta).toBe(2);
    expect(layout.freeCapacity).toBe(0);
    expect(layout.summaryReadout).toBe("5 / 3 (+2 over cap)");
    expect(layout.utilizationPercentLabel).toBeNull();
    expect(layout.segments.map((s) => s.kind)).toEqual([
      "in_flight",
      "awaiting_human_merge",
    ]);
    expect(layout.segments[0]!.width).toBeCloseTo(240, 4);
    expect(layout.segments[1]!.width).toBeCloseTo(160, 4);
  });

  it("handles max_active_backlog_items === null by omitting denominator/free-capacity and scaling In Flight vs Human Merge", () => {
    const layout = computeConwipBarLayout(
      makeInput({
        activeConwip: 4,
        inFlightCount: 3,
        awaitingHumanMergeCount: 1,
        maxActiveBacklogItems: null,
      }),
    );

    expect(layout.cap).toBeNull();
    expect(layout.freeCapacity).toBeNull();
    expect(layout.overCapacity).toBe(false);
    expect(layout.utilizationRatio).toBeNull();
    expect(layout.utilizationPercentLabel).toBeNull();
    expect(layout.summaryReadout).toBe("4 active");
    expect(layout.segments.map((s) => s.kind)).toEqual([
      "in_flight",
      "awaiting_human_merge",
    ]);
    expect(layout.segments[0]!.width).toBeCloseTo(300, 4);
    expect(layout.segments[1]!.width).toBeCloseTo(100, 4);

    const zeroActive = computeConwipBarLayout(
      makeInput({
        activeConwip: 0,
        inFlightCount: 0,
        awaitingHumanMergeCount: 0,
        maxActiveBacklogItems: null,
      }),
    );
    expect(zeroActive.segments).toHaveLength(0);
    expect(zeroActive.summaryReadout).toBe("0 active");
  });

  it("builds click-through /issues?status=... links and omits invalid repo slugs", () => {
    expect(buildConwipLinks(null)).toEqual({
      inFlightHref: "/issues?status=in_progress,awaiting_review",
      humanMergeHref: "/issues?status=awaiting_human_merge",
      escalatedHref: "/issues?status=escalated",
    });

    expect(buildConwipLinks("timfpark/fabrica")).toEqual({
      inFlightHref:
        "/issues?status=in_progress,awaiting_review&repo=timfpark%2Ffabrica",
      humanMergeHref:
        "/issues?status=awaiting_human_merge&repo=timfpark%2Ffabrica",
      escalatedHref: "/issues?status=escalated&repo=timfpark%2Ffabrica",
    });

    expect(buildConwipLinks("javascript:alert(1)")).toEqual({
      inFlightHref: "/issues?status=in_progress,awaiting_review",
      humanMergeHref: "/issues?status=awaiting_human_merge",
      escalatedHref: "/issues?status=escalated",
    });
  });

  it("plans aggregate + sorted per-repo rows for multi-repo All repositories and omits aggregate for single-repo scope", () => {
    const multiPlan = buildConwipDisplayPlan(makeSummary(), null);
    expect(multiPlan.isEmpty).toBe(false);
    expect(multiPlan.aggregate?.linkRepo).toBeNull();
    expect(multiPlan.repos.map((r) => r.repo)).toEqual([
      "octo/demo",
      "timfpark/fabrica",
    ]);

    const singleScoped = buildConwipDisplayPlan(
      makeSummary({
        repos: [makeRepoCapacity({ repo: "timfpark/fabrica" })],
        repos_total: 1,
        repos_with_cap: 1,
      }),
      "timfpark/fabrica",
    );
    expect(singleScoped.aggregate).toBeNull();
    expect(singleScoped.repos).toHaveLength(1);
    expect(singleScoped.repos[0]!.linkRepo).toBe("timfpark/fabrica");

    const emptyPlan = buildConwipDisplayPlan(
      {
        active_conwip: 0,
        in_flight_count: 0,
        awaiting_human_merge_count: 0,
        escalated_count: 0,
        max_active_backlog_items: null,
        repos_with_cap: 0,
        repos_total: 0,
        over_capacity: false,
        repos: [],
      },
      null,
    );
    expect(emptyPlan.isEmpty).toBe(true);
  });

  it("formats descriptive ARIA labels including non-consumption of escalated issues", () => {
    const layout = computeConwipBarLayout(makeInput());
    const label = formatConwipAriaLabel("timfpark/fabrica", layout);
    expect(label).toContain("timfpark/fabrica CONWIP utilization: 3 / 6 (50%)");
    expect(label).toContain("In Flight 2");
    expect(label).toContain("Held by Human Merge 1");
    expect(label).toContain("Free capacity 3");
    expect(label).toContain("Escalated 1 (excluded from CONWIP slots)");
  });
});

describe("ConwipCapacityBar component", () => {
  it("renders aggregate and per-repository gauges with accurate click-through URLs, Escalated outside bar, and strict-CSP SVG invariants", () => {
    const { container } = render(
      <MemoryRouter>
        <ConwipCapacityBar capacity={makeSummary()} activeRepo={null} />
      </MemoryRouter>,
    );

    const aggregate = screen.getByTestId("conwip-aggregate");
    expect(aggregate).toHaveTextContent("All repositories (2 repos)");
    expect(aggregate).toHaveTextContent("4 / 8");
    expect(aggregate).toHaveTextContent("50%");
    expect(aggregate).toHaveTextContent("Free capacity");

    // Aggregate links omit ?repo= in All repositories mode.
    expect(
      within(aggregate).getByRole("link", { name: /In Flight/i }),
    ).toHaveAttribute("href", "/issues?status=in_progress,awaiting_review");
    expect(
      within(aggregate).getByRole("link", { name: /Held by Human Merge/i }),
    ).toHaveAttribute("href", "/issues?status=awaiting_human_merge");
    const aggEscalated = within(aggregate).getByTestId("conwip-escalated-link");
    expect(aggEscalated).toHaveAttribute("href", "/issues?status=escalated");
    expect(aggEscalated).toHaveTextContent("Escalated");
    expect(aggEscalated).toHaveTextContent("2");
    expect(aggEscalated).toHaveTextContent("Outside CONWIP");

    // Per-repo rows scope links to ?repo=<row.repo>.
    const fabricaRow = screen.getByTestId("conwip-repo-timfpark/fabrica");
    expect(fabricaRow).toHaveTextContent("3 / 5");
    expect(
      within(fabricaRow).getByRole("link", { name: /In Flight/i }),
    ).toHaveAttribute(
      "href",
      "/issues?status=in_progress,awaiting_review&repo=timfpark%2Ffabrica",
    );
    expect(
      within(fabricaRow).getByRole("link", { name: /Held by Human Merge/i }),
    ).toHaveAttribute(
      "href",
      "/issues?status=awaiting_human_merge&repo=timfpark%2Ffabrica",
    );
    expect(
      within(fabricaRow).getByTestId("conwip-escalated-link"),
    ).toHaveAttribute(
      "href",
      "/issues?status=escalated&repo=timfpark%2Ffabrica",
    );

    // Escalated link sits outside the SVG bar container.
    const svgs = container.querySelectorAll("svg");
    expect(svgs).toHaveLength(3);
    for (const svg of svgs) {
      expect(svg.getAttribute("role")).toBe("img");
      expect(svg.querySelectorAll("text")).toHaveLength(0);
      expect(svg.querySelectorAll("[tabindex]")).toHaveLength(0);
      expect(svg.querySelectorAll("[style]")).toHaveLength(0);
    }

    // Strict CSP: zero inline styles anywhere in rendered DOM.
    expect(container.querySelectorAll("[style]")).toHaveLength(0);
  });

  it("renders Cap unreported, over_capacity (+N over cap), and cap_conflict states cleanly", () => {
    const capacity = makeSummary({
      active_conwip: 7,
      in_flight_count: 5,
      awaiting_human_merge_count: 2,
      escalated_count: 1,
      max_active_backlog_items: null,
      repos_with_cap: 1,
      repos_total: 2,
      over_capacity: false,
      repos: [
        makeRepoCapacity({
          repo: "octo/overcap",
          active_conwip: 5,
          in_flight_count: 3,
          awaiting_human_merge_count: 2,
          escalated_count: 0,
          max_active_backlog_items: 3,
          over_capacity: true,
          cap_conflict: true,
        }),
        makeRepoCapacity({
          repo: "octo/unreported",
          active_conwip: 2,
          in_flight_count: 2,
          awaiting_human_merge_count: 0,
          escalated_count: 1,
          max_active_backlog_items: null,
          over_capacity: false,
          cap_conflict: false,
        }),
      ],
    });

    const { container } = render(
      <MemoryRouter>
        <ConwipCapacityBar capacity={capacity} activeRepo={null} />
      </MemoryRouter>,
    );

    // Aggregate omits denominator/free-capacity and shows Cap unreported with partial-cap tooltip.
    const aggregate = screen.getByTestId("conwip-aggregate");
    expect(aggregate).toHaveTextContent("7 active");
    expect(aggregate).not.toHaveTextContent("Free capacity");
    const aggUnreported = within(aggregate).getByTestId(
      "conwip-cap-unreported",
    );
    expect(aggUnreported).toHaveTextContent("Cap unreported");
    expect(aggUnreported).toHaveAttribute(
      "title",
      expect.stringContaining("1 of 2 repositories reported a CONWIP cap"),
    );

    // Over-capacity + cap_conflict repo displays +2 over cap and Mixed caps badge.
    const overCapRow = screen.getByTestId("conwip-repo-octo/overcap");
    expect(
      within(overCapRow).getByTestId("conwip-over-capacity"),
    ).toHaveTextContent("5 / 3 (+2 over cap)");
    const conflictBadge = within(overCapRow).getByTestId("conwip-cap-conflict");
    expect(conflictBadge).toHaveTextContent("Mixed caps");
    expect(conflictBadge).toHaveAttribute(
      "title",
      expect.stringContaining("config rollout"),
    );

    // Unreported cap repo omits Free capacity and denominator.
    const unreportedRow = screen.getByTestId("conwip-repo-octo/unreported");
    expect(unreportedRow).toHaveTextContent("2 active");
    expect(unreportedRow).toHaveTextContent("Cap unreported");
    expect(unreportedRow).not.toHaveTextContent("Free capacity");

    expect(container.querySelectorAll("[style]")).toHaveLength(0);
    expect(container.querySelectorAll("svg text")).toHaveLength(0);
  });

  it("renders a single repository gauge without an aggregate header when scoped to one ?repo=", () => {
    const capacity = makeSummary({
      active_conwip: 2,
      in_flight_count: 1,
      awaiting_human_merge_count: 1,
      escalated_count: 0,
      max_active_backlog_items: 4,
      repos_with_cap: 1,
      repos_total: 1,
      repos: [
        makeRepoCapacity({
          repo: "timfpark/fabrica",
          active_conwip: 2,
          in_flight_count: 1,
          awaiting_human_merge_count: 1,
          escalated_count: 0,
          max_active_backlog_items: 4,
        }),
      ],
    });

    render(
      <MemoryRouter>
        <ConwipCapacityBar capacity={capacity} activeRepo="timfpark/fabrica" />
      </MemoryRouter>,
    );

    expect(screen.queryByTestId("conwip-aggregate")).not.toBeInTheDocument();
    const row = screen.getByTestId("conwip-repo-timfpark/fabrica");
    expect(row).toHaveTextContent("2 / 4");
    expect(row).toHaveTextContent("50%");
    expect(
      within(row).getByRole("link", { name: /In Flight/i }),
    ).toHaveAttribute(
      "href",
      "/issues?status=in_progress,awaiting_review&repo=timfpark%2Ffabrica",
    );
  });

  it("renders empty state notice when no repos or active capacity exist", () => {
    render(
      <MemoryRouter>
        <ConwipCapacityBar
          capacity={{
            active_conwip: 0,
            in_flight_count: 0,
            awaiting_human_merge_count: 0,
            escalated_count: 0,
            max_active_backlog_items: null,
            repos_with_cap: 0,
            repos_total: 0,
            over_capacity: false,
            repos: [],
          }}
          activeRepo={null}
        />
      </MemoryRouter>,
    );

    expect(
      screen.getByText("No active floor capacity recorded"),
    ).toBeInTheDocument();
  });

  it("renders untrusted repo text safely without raw HTML injection", () => {
    const xssRepo = '<img src=x onerror="alert(1)"><script>bad()</script>';
    const { container } = render(
      <MemoryRouter>
        <ConwipCapacityBar
          capacity={makeSummary({
            repos: [makeRepoCapacity({ repo: xssRepo })],
            repos_total: 1,
            repos_with_cap: 1,
          })}
          activeRepo={null}
        />
      </MemoryRouter>,
    );

    expect(screen.getByText(xssRepo)).toBeInTheDocument();
    expect(container.querySelectorAll("script")).toHaveLength(0);
    expect(container.querySelectorAll("img")).toHaveLength(0);
    // Invalid repo slug is omitted from click-through href.
    expect(screen.getByRole("link", { name: /In Flight/i })).toHaveAttribute(
      "href",
      "/issues?status=in_progress,awaiting_review",
    );
  });
});
