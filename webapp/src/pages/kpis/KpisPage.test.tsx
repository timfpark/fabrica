import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { MemoryRouter } from "react-router";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { components } from "../../api/client";
import { App } from "../../App";

type HealthResponse = components["schemas"]["HealthResponse"];
type FleetAgentsResponse = components["schemas"]["FleetAgentsResponse"];
type KpisSummaryResponse = components["schemas"]["KpisSummaryResponse"];
type LocksHealthResponse = components["schemas"]["LocksHealthResponse"];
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
    escalations_by_reason: {
      ci_timeout: 2,
      "needs-human": 1,
    },
    total_ai_credits: 18.45,
    credits_per_merge: 1.54,
    tokens_per_merge: 42_500,
    backlog_row_malformed_count: 0,
    backlog_prerequisite_anomaly_count: 0,
    ...overrides,
  };
}

function makeLocksHealth(
  overrides: Partial<LocksHealthResponse> = {},
): LocksHealthResponse {
  return {
    acquisitions: 40,
    contention_events: 5,
    contention_rate: 0.125,
    stale_locks_deleted: 1,
    acquire_exhausted_count: 2,
    conflict_retries: 3,
    lock_wait_ms: makeDist(850, {
      count: 40,
      p50_ms: 600,
      p90_ms: 1_500,
      p95_ms: 2_200,
    }),
    lock_hold_ms: makeDist(1_200, {
      count: 40,
      p50_ms: 950,
      p90_ms: 2_400,
      p95_ms: 3_100,
    }),
    ...overrides,
  };
}

interface FetchStubOptions {
  readonly kpis?: KpisSummaryResponse | number | Error;
  readonly locks?: LocksHealthResponse | number | Error;
}

function stubKpisFetch(options: FetchStubOptions = {}) {
  const kpis = options.kpis ?? makeKpisSummary();
  const locks = options.locks ?? makeLocksHealth();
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

      if (url.includes("/v1/locks/health")) {
        if (locks instanceof Error) {
          return Promise.reject(locks);
        }
        if (typeof locks === "number") {
          return Promise.resolve(new Response("{}", { status: locks }));
        }
        return Promise.resolve(
          new Response(JSON.stringify(locks), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );
      }

      return Promise.resolve(new Response("{}", { status: 404 }));
    });

  return { spy, recordedUrls };
}

describe("KpisPage (/kpis)", () => {
  afterEach(() => {
    vi.restoreAllMocks();
  });

  it("renders all-repository KPIs, 7-bucket stacked bar, escalations, lock health, and AI spend with zero inline styles", async () => {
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

    // 7-bucket stacked phase-wait SVG bar and orthogonal rework callout.
    expect(
      screen.getByRole("img", {
        name: /7-bucket additive mean phase-wait breakdown/,
      }),
    ).toBeInTheDocument();
    expect(screen.getByTestId("rework-callout")).toHaveTextContent("8m 00s");

    // Escalations & AI Spend panel.
    expect(screen.getByText("ci_timeout")).toBeInTheDocument();
    expect(screen.getByText("needs-human")).toBeInTheDocument();
    expect(screen.getByText("1.54")).toBeInTheDocument();

    // Lock health metrics.
    expect(screen.getByText("12.5%")).toBeInTheDocument();
    expect(screen.getByText("600ms")).toBeInTheDocument();
    expect(screen.getByText("950ms")).toBeInTheDocument();

    // All-repo slice omits `repo` and `agent` from both endpoints.
    const kpisUrl = recordedUrls.find((url) =>
      url.includes("/v1/kpis/summary"),
    );
    const locksUrl = recordedUrls.find((url) =>
      url.includes("/v1/locks/health"),
    );
    expect(kpisUrl).toBeDefined();
    expect(locksUrl).toBeDefined();
    expect(kpisUrl).not.toContain("repo=");
    expect(kpisUrl).not.toContain("agent=");
    expect(locksUrl).not.toContain("repo=");
    expect(locksUrl).not.toContain("agent=");

    // Strict CSP: zero inline styles anywhere on the page.
    expect(container.querySelectorAll("[style]")).toHaveLength(0);
  });

  it("slices /v1/kpis/summary by repo and agent while keeping /v1/locks/health strictly repo-scoped", async () => {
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

    await waitFor(() => {
      expect(screen.getByTestId("lock-health-scope-note")).toHaveTextContent(
        /Lock health is repository-scoped and not sliced by agent \(octo-agent-alejandro\[bot\]\)/,
      );
    });

    const kpisUrl = recordedUrls.find((url) =>
      url.includes("/v1/kpis/summary"),
    );
    const locksUrl = recordedUrls.find((url) =>
      url.includes("/v1/locks/health"),
    );

    expect(kpisUrl).toContain("repo=timfpark%2Ffabrica");
    expect(kpisUrl).toContain("agent=octo-agent-alejandro%5Bbot%5D");
    expect(locksUrl).toContain("repo=timfpark%2Ffabrica");
    expect(locksUrl).not.toContain("agent=");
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

  it("renders partial error notice when /v1/locks/health fails while keeping KPI summary visible", async () => {
    stubKpisFetch({ locks: 500 });

    render(
      <MemoryRouter initialEntries={["/kpis"]}>
        <App streamStatus="live" />
      </MemoryRouter>,
    );

    await waitFor(() => {
      expect(screen.getByTestId("kpi-merged-prs")).toHaveTextContent("12");
    });

    expect(screen.getByText("Unable to load lock health")).toBeInTheDocument();
    expect(screen.getByText(/HTTP 500/)).toBeInTheDocument();
  });

  it("renders top-level error notice with working Retry when both endpoints fail", async () => {
    const { spy } = stubKpisFetch({
      kpis: new Error("kpis down"),
      locks: new Error("locks down"),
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
});
