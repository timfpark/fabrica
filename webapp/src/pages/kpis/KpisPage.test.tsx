import {
  act,
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "@testing-library/react";
import { MemoryRouter } from "react-router";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { components } from "../../api/client";
import { App } from "../../App";

type HealthResponse = components["schemas"]["HealthResponse"];
type FleetAgentsResponse = components["schemas"]["FleetAgentsResponse"];
type KpisSummaryResponse = components["schemas"]["KpisSummaryResponse"];
type ReviewsEffectivenessResponse =
  components["schemas"]["ReviewsEffectivenessResponse"];
type CiBaselinesResponse = components["schemas"]["CiBaselinesResponse"];
type DurationDistribution = components["schemas"]["DurationDistribution"];

function makeDist(
  meanMs: number | null,
  overrides: Partial<DurationDistribution> = {},
): DurationDistribution {
  return {
    count: meanMs !== null ? 4 : 0,
    mean_ms: meanMs,
    p50_ms: meanMs !== null ? Math.round(meanMs * 0.85) : null,
    p90_ms: meanMs !== null ? Math.round(meanMs * 1.4) : null,
    p95_ms: meanMs !== null ? Math.round(meanMs * 1.6) : null,
    ...overrides,
  };
}

function makeHealth(): HealthResponse {
  const recentIso = new Date(Date.now() - 30_000).toISOString();
  return {
    status: "ok",
    storage_backend: "sqlite",
    schema_version: 1,
    repo_sync: [
      { repo: "timfpark/fabrica", last_synced_at: recentIso },
      { repo: "octo/demo", last_synced_at: recentIso },
    ],
  };
}

function makeFleet(): FleetAgentsResponse {
  return {
    agents: [
      {
        repo: "timfpark/fabrica",
        agent: "octo-agent-alejandro[bot]",
        run_id: "run-1",
        runner_version: "0.1.0",
        status: "active",
        active_issue_count: 1,
        last_seen_at: new Date().toISOString(),
        host_profile: {
          os: "linux",
          arch: "x86_64",
          cpu_count: 4,
          containerized: true,
        },
      },
      {
        repo: "octo/demo",
        agent: "octo-agent-beatriz[bot]",
        run_id: "run-2",
        runner_version: "0.1.0",
        status: "idle",
        active_issue_count: 0,
        last_seen_at: new Date().toISOString(),
        host_profile: {
          os: "linux",
          arch: "x86_64",
          cpu_count: 4,
          containerized: true,
        },
      },
    ],
  };
}

function makeKpisSummary(
  overrides: Partial<KpisSummaryResponse> = {},
): KpisSummaryResponse {
  return {
    merged_prs: 12,
    human_merged_prs: 3,
    active_conwip: 2,
    lead_time_ms: makeDist(7_200_000, {
      count: 12,
      p50_ms: 5_400_000,
      p90_ms: 10_800_000,
      p95_ms: 14_400_000,
    }),
    cycle_time_ms: makeDist(3_600_000, {
      count: 12,
      p50_ms: 2_700_000,
      p90_ms: 5_400_000,
      p95_ms: 7_200_000,
    }),
    phase_breakdown: {
      pre_claim_triage_wait_ms: makeDist(600_000),
      pre_claim_backlog_wait_ms: makeDist(900_000),
      active_agent_execution_ms: makeDist(1_500_000),
      remote_ci_wait_ms: makeDist(420_000),
      peer_review_queue_wait_ms: makeDist(780_000),
      human_wait_ms: makeDist(300_000),
      unattributed_gap_ms: makeDist(60_000),
      rework_ms: makeDist(480_000, { count: 3 }),
    },
    active_work: {
      issue_count: 2,
      in_progress_count: 0,
      awaiting_human_merge_count: 1,
      escalated_count: 1,
      total_active_agent_execution_ms: 1_800_000,
      total_human_wait_ms: 39_600_000,
    },
    escalations_by_reason: {
      ci_timeout: 2,
      "needs-human": 1,
    },
    total_ai_credits: 18.45,
    credits_per_merge: 1.54,
    tokens_per_merge: 42_500,
    backlog_row_malformed_count: 4,
    backlog_prerequisite_anomaly_count: 2,
    ...overrides,
  };
}

function makeReviewsEffectiveness(
  overrides: Partial<ReviewsEffectivenessResponse> = {},
): ReviewsEffectivenessResponse {
  return {
    groups: [
      {
        author_model: "claude-sonnet-4.6",
        reviewer_model: "gpt-5.4",
        review_count: 14,
        blocking_findings: 6,
        non_blocking_findings: 4,
        fixed_count: 7,
        disputed_count: 2,
        deferred_count: 1,
        first_pass_approval_rate: 0.714,
        mean_rework_rounds: 0.36,
        review_queue_wait_ms: makeDist(420_000, {
          count: 14,
          p50_ms: 360_000,
          p90_ms: 900_000,
          p95_ms: 1_200_000,
        }),
      },
    ],
    ...overrides,
  };
}

function makeCiBaselines(
  overrides: Partial<CiBaselinesResponse> = {},
): CiBaselinesResponse {
  return {
    groups: [
      {
        repo: "timfpark/fabrica",
        check_name: "rust-test",
        runner_label: "ubuntu-latest",
        branch_context: "pr",
        distribution: makeDist(120_000, {
          count: 15,
          p50_ms: 110_000,
          p90_ms: 180_000,
        }),
        recent_samples: [
          {
            ts: "2026-12-12T12:15:00Z",
            duration_ms: 115_000,
            conclusion: "success",
            head_sha: "eee555",
          },
          {
            ts: "2026-12-12T11:15:00Z",
            duration_ms: 105_000,
            conclusion: "failure",
            head_sha: "fff666",
          },
        ],
      },
      {
        repo: "timfpark/fabrica",
        check_name: "rust-test",
        runner_label: "ubuntu-latest",
        branch_context: "main",
        distribution: makeDist(130_000, {
          count: 8,
          p50_ms: 125_000,
          p90_ms: 190_000,
        }),
        recent_samples: [
          {
            ts: "2026-12-12T12:45:00Z",
            duration_ms: 125_000,
            conclusion: "success",
            merge_commit_sha: "ggg777",
          },
        ],
      },
    ],
    ...overrides,
  };
}

interface FetchStubOptions {
  readonly kpis?: KpisSummaryResponse | number | Error;
  readonly reviews?: ReviewsEffectivenessResponse | number | Error;
  readonly ciBaselines?: CiBaselinesResponse | number | Error;
}

function stubKpisFetch(options: FetchStubOptions = {}) {
  const kpis = options.kpis ?? makeKpisSummary();
  const reviews = options.reviews ?? makeReviewsEffectiveness();
  const ciBaselines = options.ciBaselines ?? makeCiBaselines();
  const recordedUrls: string[] = [];

  const spy = vi
    .spyOn(globalThis, "fetch")
    .mockImplementation((input: string | URL | Request) => {
      const url =
        typeof input === "string"
          ? input
          : input instanceof URL
            ? input.toString()
            : input.url;
      recordedUrls.push(url);

      if (url.includes("/v1/health")) {
        return Promise.resolve(
          new Response(JSON.stringify(makeHealth()), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );
      }

      if (url.includes("/v1/fleet/agents")) {
        return Promise.resolve(
          new Response(JSON.stringify(makeFleet()), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );
      }

      if (url.includes("/v1/kpis/summary")) {
        if (kpis instanceof Error) {
          return Promise.reject(kpis);
        }
        if (typeof kpis === "number") {
          return Promise.resolve(new Response("{}", { status: kpis }));
        }
        return Promise.resolve(
          new Response(JSON.stringify(kpis), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );
      }

      if (url.includes("/v1/reviews/effectiveness")) {
        if (reviews instanceof Error) {
          return Promise.reject(reviews);
        }
        if (typeof reviews === "number") {
          return Promise.resolve(new Response("{}", { status: reviews }));
        }
        return Promise.resolve(
          new Response(JSON.stringify(reviews), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );
      }

      if (url.includes("/v1/baselines/ci")) {
        if (ciBaselines instanceof Error) {
          return Promise.reject(ciBaselines);
        }
        if (typeof ciBaselines === "number") {
          return Promise.resolve(new Response("{}", { status: ciBaselines }));
        }
        return Promise.resolve(
          new Response(JSON.stringify(ciBaselines), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );
      }

      return Promise.resolve(new Response("{}", { status: 404 }));
    });

  return { spy, recordedUrls };
}

function stubDynamicKpisFetch(
  handler: (url: URL) => Response | Promise<Response>,
) {
  const recordedUrls: URL[] = [];
  const spy = vi
    .spyOn(globalThis, "fetch")
    .mockImplementation((input: string | URL | Request) => {
      const rawUrl =
        typeof input === "string"
          ? input
          : input instanceof URL
            ? input.toString()
            : input.url;
      const parsed = new URL(rawUrl, "http://127.0.0.1:5180");
      recordedUrls.push(parsed);

      if (parsed.pathname === "/v1/health") {
        return Promise.resolve(
          new Response(JSON.stringify(makeHealth()), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );
      }
      if (parsed.pathname === "/v1/fleet/agents") {
        return Promise.resolve(
          new Response(JSON.stringify(makeFleet()), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );
      }

      return Promise.resolve(handler(parsed));
    });

  return { spy, recordedUrls };
}

describe("KpisPage (/kpis)", () => {
  afterEach(() => {
    vi.useRealTimers();
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  it("renders all-repository KPIs, escalations, AI spend, and omits retired Band 3 panels and endpoints", async () => {
    const { recordedUrls } = stubKpisFetch();

    const { container } = render(
      <MemoryRouter initialEntries={["/kpis"]}>
        <App streamStatus="live" />
      </MemoryRouter>,
    );

    expect(
      screen.getByRole("heading", { name: "Engineering KPIs & Baselines" }),
    ).toBeInTheDocument();

    await waitFor(() => {
      expect(screen.getByTestId("kpi-merged-prs")).toHaveTextContent("12");
    });

    expect(screen.getByTestId("kpi-merged-prs")).toHaveTextContent(
      "3 human-merged",
    );
    expect(screen.getByTestId("kpi-lead-time")).toHaveTextContent("1h 30m");
    expect(screen.getByTestId("kpi-cycle-time")).toHaveTextContent("45m 00s");
    expect(screen.getByTestId("kpi-ai-credits")).toHaveTextContent("18.45");
    expect(screen.getByTestId("kpi-tokens-per-merge")).toHaveTextContent(
      "42.5k",
    );
    expect(screen.getByTestId("kpi-escalations-total")).toHaveTextContent("3");

    // 7-bucket stacked phase-wait SVG bar, sample scope, rework callout, and active/escalated work callout.
    expect(
      screen.getByRole("img", {
        name: /7-bucket additive mean phase-wait breakdown/,
      }),
    ).toBeInTheDocument();
    expect(screen.getByTestId("phase-wait-scope")).toHaveTextContent(
      /Per-issue means over 4 of 12 merged issues with reconciled phase telemetry \(8 pre-telemetry excluded to prevent zero-dilution\)/,
    );
    expect(screen.getByTestId("rework-callout")).toHaveTextContent("8m 00s");
    const activeCallout = screen.getByTestId("active-work-callout");
    expect(activeCallout).toHaveTextContent("30m 00s");
    expect(activeCallout).toHaveTextContent("11h 00m");
    expect(activeCallout).toHaveTextContent(
      /1 awaiting human merge, 1 escalated/,
    );

    // Escalations & AI Spend panel is retained.
    expect(screen.getByText("ci_timeout")).toBeInTheDocument();
    expect(screen.getByText("needs-human")).toBeInTheDocument();
    expect(screen.getByText("1.54")).toBeInTheDocument();

    // Retired Band 3 panels and backlog parser anomaly counters are absent.
    expect(screen.queryByText("Backlog Lock Health")).not.toBeInTheDocument();
    expect(
      screen.queryByText("Rolling Command Baselines"),
    ).not.toBeInTheDocument();
    expect(screen.queryByText("backlog.row_malformed")).not.toBeInTheDocument();
    expect(
      screen.queryByText("backlog.prerequisite_anomaly"),
    ).not.toBeInTheDocument();

    // Zero requests made to retired endpoints on /kpis.
    expect(recordedUrls.some((url) => url.includes("/v1/locks/health"))).toBe(
      false,
    );
    expect(
      recordedUrls.some((url) => url.includes("/v1/baselines/commands")),
    ).toBe(false);

    // All-repo slice omits `repo` and `agent` from retained endpoints.
    for (const endpoint of [
      "/v1/kpis/summary",
      "/v1/reviews/effectiveness",
      "/v1/baselines/ci",
    ]) {
      const url = recordedUrls.find((item) => item.includes(endpoint));
      expect(url).toBeDefined();
      expect(url).not.toContain("repo=");
      expect(url).not.toContain("agent=");
    }

    // Strict CSP: zero inline styles anywhere on the page.
    expect(container.querySelectorAll("[style]")).toHaveLength(0);
  });

  it("renders untrusted escalation reason text safely without raw HTML injection", async () => {
    const xssPayload = '<script>alert("xss")</script><img src=x onerror=1>';
    stubKpisFetch({
      kpis: makeKpisSummary({
        escalations_by_reason: {
          [xssPayload]: 4,
        },
      }),
    });

    const { container } = render(
      <MemoryRouter initialEntries={["/kpis?repo=timfpark/fabrica"]}>
        <App streamStatus="live" />
      </MemoryRouter>,
    );

    expect(await screen.findByText(xssPayload)).toBeInTheDocument();
    expect(container.querySelectorAll("script")).toHaveLength(0);
    expect(container.querySelectorAll("img")).toHaveLength(0);
  });

  it("renders top-level error notice with working Retry when /v1/kpis/summary fails", async () => {
    const { spy } = stubKpisFetch({
      kpis: new Error("kpis down"),
    });

    render(
      <MemoryRouter initialEntries={["/kpis"]}>
        <App streamStatus="live" />
      </MemoryRouter>,
    );

    expect(
      await screen.findByText("Unable to load engineering KPIs"),
    ).toBeInTheDocument();

    const callsBeforeRetry = spy.mock.calls.length;
    fireEvent.click(screen.getByRole("button", { name: "Retry" }));

    await waitFor(() => {
      expect(spy.mock.calls.length).toBeGreaterThan(callsBeforeRetry);
    });
  });

  it("clarifies when no active or escalated issues are in flight", async () => {
    stubKpisFetch({
      kpis: makeKpisSummary({
        merged_prs: 4,
        active_work: {
          issue_count: 0,
          in_progress_count: 0,
          awaiting_human_merge_count: 0,
          escalated_count: 0,
          total_active_agent_execution_ms: 0,
          total_human_wait_ms: 0,
        },
      }),
    });

    render(
      <MemoryRouter initialEntries={["/kpis"]}>
        <App streamStatus="live" />
      </MemoryRouter>,
    );

    await waitFor(() => {
      expect(screen.getByTestId("active-work-callout")).toHaveTextContent(
        /No active, awaiting-human-merge, or escalated issues are currently in flight/,
      );
    });
    expect(screen.getByTestId("phase-wait-scope")).toHaveTextContent(
      /Per-issue means over 4 merged issues with reconciled phase telemetry\./,
    );
  });

  it("renders Review Effectiveness calibration and dual-branch CI Baselines when post-merge main samples exist", async () => {
    const { recordedUrls } = stubKpisFetch();

    const { container } = render(
      <MemoryRouter initialEntries={["/kpis"]}>
        <App streamStatus="live" />
      </MemoryRouter>,
    );

    // Review Effectiveness table grouped by (author_model, reviewer_model).
    expect(await screen.findByText("claude-sonnet-4.6")).toBeInTheDocument();
    expect(screen.getByText("reviewed by gpt-5.4")).toBeInTheDocument();
    expect(screen.getByText("6B / 4NB")).toBeInTheDocument();
    expect(screen.getByText("70.0%")).toBeInTheDocument();
    expect(screen.getByText("20.0%")).toBeInTheDocument();
    expect(screen.getByText("10.0%")).toBeInTheDocument();
    expect(screen.getByText("71.4%")).toBeInTheDocument();
    expect(screen.getByText("0.36")).toBeInTheDocument();
    expect(screen.getByText("6m 00s / 15m 00s")).toBeInTheDocument();

    // Rolling CI Baselines paired pre-merge PR vs post-merge main + legend.
    const ciTable = screen.getByRole("table", {
      name: /Rolling CI check baselines/,
    });
    expect(
      within(ciTable).getByRole("columnheader", {
        name: "Pre-merge PR (p50 / p90)",
      }),
    ).toBeInTheDocument();
    expect(
      within(ciTable).getByRole("columnheader", {
        name: "Post-merge main (p50 / p90)",
      }),
    ).toBeInTheDocument();
    expect(
      within(ciTable).getByRole("columnheader", { name: "p50 delta" }),
    ).toBeInTheDocument();
    expect(screen.getByLabelText("Branch context legend")).toBeInTheDocument();

    expect(screen.getByText("rust-test")).toBeInTheDocument();
    expect(screen.getByText("ubuntu-latest")).toBeInTheDocument();
    expect(screen.getByText("1m 50s / 3m 00s")).toBeInTheDocument();
    expect(screen.getByText("2m 05s / 3m 10s")).toBeInTheDocument();
    expect(screen.getByText("+15.0s")).toBeInTheDocument();

    expect(
      screen.getByRole("img", {
        name: /rust-test \(ubuntu-latest\) post-merge main trend: 1 sample at 2m 05s/,
      }),
    ).toBeInTheDocument();

    expect(
      recordedUrls.some((url) => url.includes("/v1/baselines/commands")),
    ).toBe(false);

    // Strict CSP invariant: zero inline styles anywhere on the page.
    expect(container.querySelectorAll("[style]")).toHaveLength(0);
  });

  it("streamlines CiBaselinesPanel when no post-merge main samples exist and preserves non-pr/non-main branch_context rows", async () => {
    stubKpisFetch({
      ciBaselines: {
        groups: [
          {
            repo: "timfpark/fabrica",
            check_name: "rust-test",
            runner_label: "ubuntu-latest",
            branch_context: "pr",
            distribution: makeDist(120_000, {
              count: 15,
              p50_ms: 110_000,
              p90_ms: 180_000,
            }),
            recent_samples: [
              {
                ts: "2026-12-12T12:15:00Z",
                duration_ms: 115_000,
                conclusion: "success",
              },
            ],
          },
          {
            repo: "timfpark/fabrica",
            check_name: "rust-test",
            runner_label: "ubuntu-latest",
            branch_context: "unknown",
            distribution: makeDist(95_000, {
              count: 4,
              p50_ms: 90_000,
              p90_ms: 140_000,
            }),
            recent_samples: [
              {
                ts: "2026-12-12T11:30:00Z",
                duration_ms: 90_000,
                conclusion: "success",
              },
            ],
          },
        ],
      },
    });

    const { container } = render(
      <MemoryRouter initialEntries={["/kpis"]}>
        <App streamStatus="live" />
      </MemoryRouter>,
    );

    const ciTable = await screen.findByRole("table", {
      name: "Rolling CI check baselines",
    });

    // Streamlined columns only; dual-branch columns and legend omitted.
    expect(
      within(ciTable).getByRole("columnheader", { name: "Repository" }),
    ).toBeInTheDocument();
    expect(
      within(ciTable).getByRole("columnheader", { name: "CI check" }),
    ).toBeInTheDocument();
    expect(
      within(ciTable).getByRole("columnheader", { name: "Runner" }),
    ).toBeInTheDocument();
    expect(
      within(ciTable).getByRole("columnheader", {
        name: "Duration (p50 / p90)",
      }),
    ).toBeInTheDocument();
    expect(
      within(ciTable).getByRole("columnheader", { name: "Samples (n)" }),
    ).toBeInTheDocument();
    expect(
      within(ciTable).getByRole("columnheader", { name: "Recent trend" }),
    ).toBeInTheDocument();

    expect(
      within(ciTable).queryByRole("columnheader", { name: /Post-merge main/ }),
    ).not.toBeInTheDocument();
    expect(
      within(ciTable).queryByRole("columnheader", { name: "p50 delta" }),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByLabelText("Branch context legend"),
    ).not.toBeInTheDocument();

    // Both the standard PR row and the distinct `unknown` context row render cleanly.
    const rows = within(ciTable).getAllByRole("row");
    expect(rows).toHaveLength(3); // 1 header + 2 data rows
    expect(rows[1]).toHaveTextContent("rust-test");
    expect(rows[1]).toHaveTextContent("1m 50s / 3m 00s");
    expect(rows[1]).toHaveTextContent("15");

    expect(rows[2]).toHaveTextContent("rust-test");
    expect(rows[2]).toHaveTextContent("unknown");
    expect(rows[2]).toHaveTextContent("1m 30s / 2m 20s");
    expect(rows[2]).toHaveTextContent("4");

    expect(
      screen.getByRole("img", {
        name: /rust-test \(ubuntu-latest\) unknown trend: 1 sample at 1m 30s/,
      }),
    ).toBeInTheDocument();
    expect(container.querySelectorAll("[style]")).toHaveLength(0);
  });

  it("renders non-pr/non-main branch_context groups as distinct rows alongside paired PR/main rows without skewing p50 delta", async () => {
    const baseGroups = makeCiBaselines().groups;
    stubKpisFetch({
      ciBaselines: {
        groups: [
          ...baseGroups,
          {
            repo: "timfpark/fabrica",
            check_name: "rust-test",
            runner_label: "ubuntu-latest",
            branch_context: "release",
            distribution: makeDist(200_000, {
              count: 3,
              p50_ms: 195_000,
              p90_ms: 240_000,
            }),
            recent_samples: [
              {
                ts: "2026-12-12T13:00:00Z",
                duration_ms: 195_000,
                conclusion: "success",
              },
            ],
          },
        ],
      },
    });

    render(
      <MemoryRouter initialEntries={["/kpis?repo=timfpark/fabrica"]}>
        <App streamStatus="live" />
      </MemoryRouter>,
    );

    const ciTable = await screen.findByRole("table", {
      name: /Rolling CI check baselines comparing pre-merge PR and post-merge main durations/,
    });

    const rows = within(ciTable).getAllByRole("row");
    expect(rows).toHaveLength(3); // header + paired PR/main row + distinct release row

    // Paired PR/main row preserves exact +15.0s delta without release contaminating PR.
    expect(rows[1]).toHaveTextContent("1m 50s / 3m 00s");
    expect(rows[1]).toHaveTextContent("2m 05s / 3m 10s");
    expect(rows[1]).toHaveTextContent("+15.0s");

    // Distinct release row shows its actual branch_context badge, duration, and neutral delta.
    expect(rows[2]).toHaveTextContent("rust-test");
    expect(rows[2]).toHaveTextContent("release");
    expect(rows[2]).toHaveTextContent("3m 15s / 4m 00s");
    expect(rows[2]).toHaveTextContent("n=3");
    expect(rows[2]).toHaveTextContent("—");
  });

  it("slices KPI summary, Review Effectiveness, and CI Baselines by repo and agent", async () => {
    const { recordedUrls } = stubKpisFetch();

    render(
      <MemoryRouter
        initialEntries={[
          "/kpis?repo=timfpark/fabrica&agent=octo-agent-alejandro%5Bbot%5D&window=7d",
        ]}
      >
        <App streamStatus="live" />
      </MemoryRouter>,
    );

    expect(await screen.findByText("claude-sonnet-4.6")).toBeInTheDocument();
    expect(await screen.findByText("rust-test")).toBeInTheDocument();

    for (const endpoint of [
      "/v1/kpis/summary",
      "/v1/reviews/effectiveness",
      "/v1/baselines/ci",
    ]) {
      const url = recordedUrls.find((item) => item.includes(endpoint));
      expect(url).toContain("repo=timfpark%2Ffabrica");
      expect(url).toContain("agent=octo-agent-alejandro%5Bbot%5D");
    }
  });

  it("isolates Review Effectiveness and CI Baselines empty/error states from core KPI failures", async () => {
    stubKpisFetch({
      kpis: 500,
      reviews: makeReviewsEffectiveness(),
      ciBaselines: { groups: [] },
    });

    render(
      <MemoryRouter initialEntries={["/kpis"]}>
        <App streamStatus="live" />
      </MemoryRouter>,
    );

    // Core KPI failure does not block Review Effectiveness or CI Baselines panels.
    expect(
      await screen.findByText("Unable to load engineering KPIs"),
    ).toBeInTheDocument();
    expect(await screen.findByText("claude-sonnet-4.6")).toBeInTheDocument();
    expect(
      await screen.findByText("No CI baselines recorded"),
    ).toBeInTheDocument();
  });

  it("renders untrusted model, CI check, runner, and branch_context strings safely without raw HTML injection", async () => {
    const xss = '<img src=x onerror="alert(1)"><script>bad()</script>';
    stubKpisFetch({
      reviews: makeReviewsEffectiveness({
        groups: [
          {
            ...makeReviewsEffectiveness().groups[0]!,
            author_model: xss,
            reviewer_model: `${xss}-rev`,
          },
        ],
      }),
      ciBaselines: makeCiBaselines({
        groups: [
          {
            ...makeCiBaselines().groups[0]!,
            check_name: `${xss}-ci`,
            runner_label: `${xss}-runner`,
            branch_context: `${xss}-ctx`,
          },
        ],
      }),
    });

    const { container } = render(
      <MemoryRouter initialEntries={["/kpis?repo=timfpark/fabrica"]}>
        <App streamStatus="live" />
      </MemoryRouter>,
    );

    expect(await screen.findByText(xss)).toBeInTheDocument();
    expect(screen.getByText(`${xss}-ci`)).toBeInTheDocument();
    expect(screen.getByText(`${xss}-runner`)).toBeInTheDocument();
    expect(screen.getAllByText(`${xss}-ctx`).length).toBeGreaterThanOrEqual(1);

    expect(container.querySelectorAll("script")).toHaveLength(0);
    expect(container.querySelectorAll("img")).toHaveLength(0);
    expect(container.querySelectorAll("[style]")).toHaveLength(0);
  });

  it("clears stale cross-scope data on pending/failed scope changes and discards stale responses across all retained /kpis panels", async () => {
    let resolveDemoKpis: ((response: Response) => void) | null = null;
    let resolveDemoReviews: ((response: Response) => void) | null = null;
    let resolveDemoCi: ((response: Response) => void) | null = null;

    stubDynamicKpisFetch((url) => {
      const repo = url.searchParams.get("repo");
      const agent = url.searchParams.get("agent");

      if (repo === "octo/demo") {
        if (url.pathname === "/v1/kpis/summary") {
          return new Promise<Response>((resolve) => {
            resolveDemoKpis = resolve;
          });
        }
        if (url.pathname === "/v1/reviews/effectiveness") {
          return new Promise<Response>((resolve) => {
            resolveDemoReviews = resolve;
          });
        }
        if (url.pathname === "/v1/baselines/ci") {
          return new Promise<Response>((resolve) => {
            resolveDemoCi = resolve;
          });
        }
      }

      if (agent === "octo-agent-beatriz[bot]") {
        return new Response(JSON.stringify({ message: "boom" }), {
          status: 500,
          headers: { "Content-Type": "application/json" },
        });
      }

      if (url.pathname === "/v1/kpis/summary") {
        return new Response(JSON.stringify(makeKpisSummary()), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }
      if (url.pathname === "/v1/reviews/effectiveness") {
        return new Response(JSON.stringify(makeReviewsEffectiveness()), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }
      if (url.pathname === "/v1/baselines/ci") {
        return new Response(JSON.stringify(makeCiBaselines()), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }
      return new Response("{}", { status: 404 });
    });

    render(
      <MemoryRouter initialEntries={["/kpis"]}>
        <App streamStatus="live" />
      </MemoryRouter>,
    );

    // Wait for initial All-repos scope to populate all three panels.
    expect(await screen.findByTestId("kpi-merged-prs")).toHaveTextContent("12");
    expect(await screen.findByText("claude-sonnet-4.6")).toBeInTheDocument();
    expect(await screen.findByText("rust-test")).toBeInTheDocument();

    // 1. Switch repository to octo/demo (pending promises) -> all three panels immediately clear stale data and show loading.
    const repoSelect = screen.getByRole("combobox", { name: "Repository" });
    await waitFor(() => {
      expect(
        within(repoSelect).getByRole("option", { name: "octo/demo" }),
      ).toBeInTheDocument();
    });
    fireEvent.change(repoSelect, { target: { value: "octo/demo" } });

    expect(screen.getByText("Loading engineering KPIs")).toBeInTheDocument();
    expect(
      screen.getByText("Loading review effectiveness"),
    ).toBeInTheDocument();
    expect(screen.getByText("Loading CI baselines")).toBeInTheDocument();
    expect(screen.queryByTestId("kpi-merged-prs")).not.toBeInTheDocument();
    expect(screen.queryByText("claude-sonnet-4.6")).not.toBeInTheDocument();
    expect(screen.queryByText("rust-test")).not.toBeInTheDocument();

    // 2. Reject octo/demo requests with HTTP 500 -> full error notices appear with zero stale data.
    expect(resolveDemoKpis).not.toBeNull();
    expect(resolveDemoReviews).not.toBeNull();
    expect(resolveDemoCi).not.toBeNull();

    await act(async () => {
      resolveDemoKpis!(new Response("{}", { status: 500 }));
      resolveDemoReviews!(new Response("{}", { status: 500 }));
      resolveDemoCi!(new Response("{}", { status: 404 }));
      await Promise.resolve();
    });

    expect(
      await screen.findByText("Unable to load engineering KPIs"),
    ).toBeInTheDocument();
    expect(
      await screen.findByText("Unable to load review effectiveness"),
    ).toBeInTheDocument();
    expect(
      await screen.findByText("Unable to load CI baselines"),
    ).toBeInTheDocument();
    expect(
      screen.queryByText("KPI summary refresh failed"),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByText("Review effectiveness refresh failed"),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByText("CI baselines refresh failed"),
    ).not.toBeInTheDocument();
    expect(screen.queryByTestId("kpi-merged-prs")).not.toBeInTheDocument();
    expect(screen.queryByText("claude-sonnet-4.6")).not.toBeInTheDocument();
    expect(screen.queryByText("rust-test")).not.toBeInTheDocument();

    // 3. Switch back to All repositories (succeeds), then switch agent to failing beatriz[bot] -> clears again.
    fireEvent.change(repoSelect, { target: { value: "" } });
    expect(await screen.findByTestId("kpi-merged-prs")).toHaveTextContent("12");
    expect(await screen.findByText("claude-sonnet-4.6")).toBeInTheDocument();
    expect(await screen.findByText("rust-test")).toBeInTheDocument();

    const agentSelect = screen.getByRole("combobox", { name: "Agent" });
    await waitFor(() => {
      expect(
        within(agentSelect).getByRole("option", {
          name: "octo-agent-beatriz[bot]",
        }),
      ).toBeInTheDocument();
    });
    fireEvent.change(agentSelect, {
      target: { value: "octo-agent-beatriz[bot]" },
    });

    expect(
      await screen.findByText("Unable to load engineering KPIs"),
    ).toBeInTheDocument();
    expect(
      await screen.findByText("Unable to load review effectiveness"),
    ).toBeInTheDocument();
    expect(
      await screen.findByText("Unable to load CI baselines"),
    ).toBeInTheDocument();
    expect(screen.queryByTestId("kpi-merged-prs")).not.toBeInTheDocument();
    expect(screen.queryByText("claude-sonnet-4.6")).not.toBeInTheDocument();
    expect(screen.queryByText("rust-test")).not.toBeInTheDocument();
  });

  it("discards late-resolving responses from an abandoned scope across all retained /kpis panels", async () => {
    let resolveStaleKpis: ((response: Response) => void) | null = null;
    let resolveStaleReviews: ((response: Response) => void) | null = null;
    let resolveStaleCi: ((response: Response) => void) | null = null;

    stubDynamicKpisFetch((url) => {
      const repo = url.searchParams.get("repo");
      if (repo === "octo/demo") {
        if (url.pathname === "/v1/kpis/summary") {
          return new Promise<Response>((resolve) => {
            resolveStaleKpis = resolve;
          });
        }
        if (url.pathname === "/v1/reviews/effectiveness") {
          return new Promise<Response>((resolve) => {
            resolveStaleReviews = resolve;
          });
        }
        if (url.pathname === "/v1/baselines/ci") {
          return new Promise<Response>((resolve) => {
            resolveStaleCi = resolve;
          });
        }
      }

      if (url.pathname === "/v1/kpis/summary") {
        return new Response(
          JSON.stringify(
            makeKpisSummary({
              merged_prs: repo === "timfpark/fabrica" ? 7 : 12,
            }),
          ),
          {
            status: 200,
            headers: { "Content-Type": "application/json" },
          },
        );
      }
      if (url.pathname === "/v1/reviews/effectiveness") {
        return new Response(
          JSON.stringify(
            makeReviewsEffectiveness({
              groups: [
                {
                  ...makeReviewsEffectiveness().groups[0]!,
                  author_model:
                    repo === "timfpark/fabrica"
                      ? "active-fabrica-model"
                      : "claude-sonnet-4.6",
                },
              ],
            }),
          ),
          {
            status: 200,
            headers: { "Content-Type": "application/json" },
          },
        );
      }
      if (url.pathname === "/v1/baselines/ci") {
        return new Response(
          JSON.stringify(
            makeCiBaselines({
              groups: [
                {
                  ...makeCiBaselines().groups[0]!,
                  check_name:
                    repo === "timfpark/fabrica"
                      ? "active-fabrica-check"
                      : "rust-test",
                },
              ],
            }),
          ),
          {
            status: 200,
            headers: { "Content-Type": "application/json" },
          },
        );
      }
      return new Response("{}", { status: 404 });
    });

    render(
      <MemoryRouter initialEntries={["/kpis"]}>
        <App streamStatus="live" />
      </MemoryRouter>,
    );

    expect(await screen.findByTestId("kpi-merged-prs")).toHaveTextContent("12");

    const repoSelect = screen.getByRole("combobox", { name: "Repository" });
    await waitFor(() => {
      expect(
        within(repoSelect).getByRole("option", { name: "octo/demo" }),
      ).toBeInTheDocument();
    });

    // Switch to octo/demo (leaves requests pending), then immediately switch to timfpark/fabrica.
    fireEvent.change(repoSelect, { target: { value: "octo/demo" } });
    expect(resolveStaleKpis).not.toBeNull();
    expect(resolveStaleReviews).not.toBeNull();
    expect(resolveStaleCi).not.toBeNull();

    fireEvent.change(repoSelect, { target: { value: "timfpark/fabrica" } });

    expect(await screen.findByTestId("kpi-merged-prs")).toHaveTextContent("7");
    expect(await screen.findByText("active-fabrica-model")).toBeInTheDocument();
    expect(await screen.findByText("active-fabrica-check")).toBeInTheDocument();

    // Resolving the abandoned octo/demo requests must not overwrite active timfpark/fabrica state.
    await act(async () => {
      resolveStaleKpis!(
        new Response(JSON.stringify(makeKpisSummary({ merged_prs: 999 })), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        }),
      );
      resolveStaleReviews!(
        new Response(
          JSON.stringify(
            makeReviewsEffectiveness({
              groups: [
                {
                  ...makeReviewsEffectiveness().groups[0]!,
                  author_model: "stale-demo-model",
                },
              ],
            }),
          ),
          {
            status: 200,
            headers: { "Content-Type": "application/json" },
          },
        ),
      );
      resolveStaleCi!(
        new Response(
          JSON.stringify(
            makeCiBaselines({
              groups: [
                {
                  ...makeCiBaselines().groups[0]!,
                  check_name: "stale-demo-check",
                },
              ],
            }),
          ),
          {
            status: 200,
            headers: { "Content-Type": "application/json" },
          },
        ),
      );
      await Promise.resolve();
    });

    expect(screen.getByTestId("kpi-merged-prs")).toHaveTextContent("7");
    expect(screen.getByText("active-fabrica-model")).toBeInTheDocument();
    expect(screen.getByText("active-fabrica-check")).toBeInTheDocument();
    expect(screen.queryByText("stale-demo-model")).not.toBeInTheDocument();
    expect(screen.queryByText("stale-demo-check")).not.toBeInTheDocument();
  });

  it("retains last-known same-scope metrics under inline refresh-error notices on poll failure across all retained /kpis panels", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-12-13T10:00:00.000Z"));
    vi.stubGlobal("EventSource", undefined);

    let kpisAttempt = 0;
    let reviewsAttempt = 0;
    let ciAttempt = 0;

    stubDynamicKpisFetch((url) => {
      if (url.pathname === "/v1/kpis/summary") {
        kpisAttempt += 1;
        if (kpisAttempt === 2) {
          return new Response("{}", { status: 503 });
        }
        return new Response(
          JSON.stringify(
            makeKpisSummary({ merged_prs: kpisAttempt >= 3 ? 15 : 12 }),
          ),
          {
            status: 200,
            headers: { "Content-Type": "application/json" },
          },
        );
      }
      if (url.pathname === "/v1/reviews/effectiveness") {
        reviewsAttempt += 1;
        if (reviewsAttempt === 2) {
          return new Response("{}", { status: 503 });
        }
        return new Response(JSON.stringify(makeReviewsEffectiveness()), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }
      if (url.pathname === "/v1/baselines/ci") {
        ciAttempt += 1;
        if (ciAttempt === 2) {
          return new Response("{}", { status: 503 });
        }
        return new Response(JSON.stringify(makeCiBaselines()), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }
      return new Response("{}", { status: 404 });
    });

    render(
      <MemoryRouter initialEntries={["/kpis?window=7d"]}>
        <App />
      </MemoryRouter>,
    );

    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(screen.getByTestId("kpi-merged-prs")).toHaveTextContent("12");
    expect(screen.getByText("claude-sonnet-4.6")).toBeInTheDocument();
    expect(screen.getByText("rust-test")).toBeInTheDocument();

    // Trigger same-scope 60s poll refresh which returns HTTP 503 across all three endpoints.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(60_000);
    });

    // Last-known data remains visible alongside inline refresh-error notices.
    expect(screen.getByTestId("kpi-merged-prs")).toHaveTextContent("12");
    expect(screen.getByText("claude-sonnet-4.6")).toBeInTheDocument();
    expect(screen.getByText("rust-test")).toBeInTheDocument();
    expect(screen.getByText("KPI summary refresh failed")).toBeInTheDocument();
    expect(
      screen.getByText("Review effectiveness refresh failed"),
    ).toBeInTheDocument();
    expect(screen.getByText("CI baselines refresh failed")).toBeInTheDocument();

    // Next same-scope poll recovers cleanly and clears inline error banners.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(60_000);
    });

    expect(screen.getByTestId("kpi-merged-prs")).toHaveTextContent("15");
    expect(
      screen.queryByText("KPI summary refresh failed"),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByText("Review effectiveness refresh failed"),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByText("CI baselines refresh failed"),
    ).not.toBeInTheDocument();
  });

  it("recomputes rolling preset timeBounds across all retained /kpis panels on poll refresh", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-12-13T10:00:00.000Z"));
    vi.stubGlobal("EventSource", undefined);

    const { recordedUrls } = stubKpisFetch();

    render(
      <MemoryRouter initialEntries={["/kpis?window=7d"]}>
        <App />
      </MemoryRouter>,
    );

    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });
    // Slow poll interval on /kpis is 60s.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(60_000);
    });

    const endpoints = [
      "/v1/kpis/summary",
      "/v1/reviews/effectiveness",
      "/v1/baselines/ci",
    ];
    for (const endpoint of endpoints) {
      const bounds = recordedUrls
        .filter((url) => url.includes(endpoint))
        .map((url) => {
          const parsed = new URL(url);
          return {
            from: parsed.searchParams.get("from"),
            to: parsed.searchParams.get("to"),
          };
        });
      expect(bounds).toEqual([
        {
          from: "2026-12-06T10:00:00.000Z",
          to: "2026-12-13T10:00:00.000Z",
        },
        {
          from: "2026-12-06T10:01:00.000Z",
          to: "2026-12-13T10:01:00.000Z",
        },
      ]);
    }
    expect(
      recordedUrls.some(
        (url) =>
          url.includes("/v1/locks/health") ||
          url.includes("/v1/baselines/commands"),
      ),
    ).toBe(false);
  });

  it("keeps explicit custom timeBounds fixed across all retained /kpis panels on poll refresh", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-12-13T10:00:00.000Z"));
    vi.stubGlobal("EventSource", undefined);

    const { recordedUrls } = stubKpisFetch();

    render(
      <MemoryRouter
        initialEntries={[
          "/kpis?from=2026-12-10T00:00:00Z&to=2026-12-12T00:00:00Z",
        ]}
      >
        <App />
      </MemoryRouter>,
    );

    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(60_000);
    });

    const endpoints = [
      "/v1/kpis/summary",
      "/v1/reviews/effectiveness",
      "/v1/baselines/ci",
    ];
    for (const endpoint of endpoints) {
      const bounds = recordedUrls
        .filter((url) => url.includes(endpoint))
        .map((url) => {
          const parsed = new URL(url);
          return {
            from: parsed.searchParams.get("from"),
            to: parsed.searchParams.get("to"),
          };
        });
      expect(bounds).toEqual([
        {
          from: "2026-12-10T00:00:00Z",
          to: "2026-12-12T00:00:00Z",
        },
        {
          from: "2026-12-10T00:00:00Z",
          to: "2026-12-12T00:00:00Z",
        },
      ]);
    }
  });
});
