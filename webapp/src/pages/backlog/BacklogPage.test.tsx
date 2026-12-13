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
type LocksHealthResponse = components["schemas"]["LocksHealthResponse"];
type IssuesListResponse = components["schemas"]["IssuesListResponse"];
type IssueLifecycleSummary = components["schemas"]["IssueLifecycleSummary"];
type DurationDistribution = components["schemas"]["DurationDistribution"];

function makeDist(
  meanMs: number | null,
  overrides: Partial<DurationDistribution> = {},
): DurationDistribution {
  return {
    count: meanMs !== null ? 8 : 0,
    mean_ms: meanMs,
    p50_ms: meanMs !== null ? Math.round(meanMs * 0.8) : null,
    p90_ms: meanMs !== null ? Math.round(meanMs * 1.5) : null,
    p95_ms: meanMs !== null ? Math.round(meanMs * 1.8) : null,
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

function makeKpisSummary(
  overrides: Partial<KpisSummaryResponse> = {},
): KpisSummaryResponse {
  const emptyDist = makeDist(null);
  return {
    merged_prs: 14,
    human_merged_prs: 2,
    active_conwip: 4,
    lead_time_ms: emptyDist,
    cycle_time_ms: emptyDist,
    phase_breakdown: {
      pre_claim_triage_wait_ms: emptyDist,
      pre_claim_backlog_wait_ms: emptyDist,
      active_agent_execution_ms: emptyDist,
      remote_ci_wait_ms: emptyDist,
      peer_review_queue_wait_ms: emptyDist,
      human_wait_ms: emptyDist,
      unattributed_gap_ms: emptyDist,
      rework_ms: emptyDist,
    },
    active_work: {
      issue_count: 0,
      in_progress_count: 0,
      awaiting_human_merge_count: 0,
      escalated_count: 0,
      total_active_agent_execution_ms: 0,
      total_human_wait_ms: 0,
    },
    escalations_by_reason: {},
    total_ai_credits: 12.5,
    credits_per_merge: 0.89,
    tokens_per_merge: 18_400,
    backlog_row_malformed_count: 2,
    backlog_prerequisite_anomaly_count: 1,
    ...overrides,
  };
}

function makeLocksHealth(
  overrides: Partial<LocksHealthResponse> = {},
): LocksHealthResponse {
  return {
    acquisitions: 42,
    contention_events: 5,
    contention_rate: 5 / 42,
    stale_locks_deleted: 2,
    acquire_exhausted_count: 1,
    conflict_retries: 4,
    lock_wait_ms: makeDist(600, {
      count: 42,
      p50_ms: 450,
      p90_ms: 1_800,
      p95_ms: 2_400,
    }),
    lock_hold_ms: makeDist(1_200, {
      count: 42,
      p50_ms: 950,
      p90_ms: 3_100,
      p95_ms: 4_200,
    }),
    ...overrides,
  };
}

function makeFleetAgent(
  overrides: Partial<FleetAgentsResponse["agents"][number]> = {},
): FleetAgentsResponse["agents"][number] {
  return {
    repo: "timfpark/fabrica",
    agent: "octo-agent-alejandro[bot]",
    run_id: "run-1",
    runner_version: "0.1.0",
    status: "active",
    active_issue_count: 1,
    issue_number: 151,
    pr_number: 204,
    stage: "implementation",
    last_seen_at: new Date().toISOString(),
    host_profile: {
      os: "linux",
      arch: "x86_64",
      cpu_count: 4,
      containerized: true,
    },
    ...overrides,
  };
}

function makeIssueSummary(
  overrides: Partial<IssueLifecycleSummary> = {},
): IssueLifecycleSummary {
  const tenMinAgo = new Date(Date.now() - 10 * 60_000).toISOString();
  const fiveMinAgo = new Date(Date.now() - 5 * 60_000).toISOString();
  return {
    repo: "timfpark/fabrica",
    issue_number: 151,
    issue_trace_id: "trace-timfpark-fabrica-151",
    status: "in_progress",
    owner_agent: "octo-agent-alejandro[bot]",
    pr_number: 204,
    first_claimed_at: tenMinAgo,
    pr_opened_at: null,
    handoff_at: null,
    lead_time_ms: null,
    cycle_time_ms: null,
    pre_claim_triage_wait_ms: 0,
    pre_claim_backlog_wait_ms: 0,
    active_agent_execution_ms: 600_000,
    remote_ci_wait_ms: 0,
    peer_review_queue_wait_ms: 0,
    human_wait_ms: 0,
    unattributed_gap_ms: 0,
    rework_ms: 0,
    review_rounds: 0,
    rework_rounds: 0,
    escalation_count: 0,
    total_ai_credits: 1.2,
    total_input_tokens: 8_000,
    total_output_tokens: 2_000,
    updated_at: fiveMinAgo,
    ...overrides,
  };
}

interface MockBacklogFixtures {
  readonly summary?: KpisSummaryResponse | number | Error;
  readonly fleet?: FleetAgentsResponse | number | Error;
  readonly locks?: LocksHealthResponse | number | Error;
  readonly issues?: ReadonlyArray<IssueLifecycleSummary> | number | Error;
  readonly issuesHandler?: (url: URL) => IssuesListResponse | number | Error;
}

function stubBacklogFetch(fixtures: MockBacklogFixtures = {}) {
  const requestedUrls: string[] = [];
  const methodsUsed: string[] = [];

  const summaryFixture = fixtures.summary ?? makeKpisSummary();
  const fleetFixture = fixtures.fleet ?? {
    agents: [
      makeFleetAgent(),
      makeFleetAgent({
        repo: "octo/demo",
        agent: "octo-agent-alejandro[bot]",
        active_issue_count: 1,
        issue_number: 77,
        pr_number: null,
      }),
      makeFleetAgent({
        repo: "octo/demo",
        agent: "octo-agent-beatriz[bot]",
        status: "idle",
        active_issue_count: 0,
        issue_number: null,
        pr_number: null,
      }),
    ],
  };
  const locksFixture = fixtures.locks ?? makeLocksHealth();
  const issuesFixture = fixtures.issues ?? [
    makeIssueSummary({
      repo: "timfpark/fabrica",
      issue_number: 151,
      issue_trace_id: "trace-151",
      status: "in_progress",
      owner_agent: "octo-agent-alejandro[bot]",
      pr_number: 204,
    }),
    makeIssueSummary({
      repo: "timfpark/fabrica",
      issue_number: 149,
      issue_trace_id: "trace-149",
      status: "awaiting_human_merge",
      owner_agent: "octo-agent-beatriz[bot]",
      pr_number: 201,
      handoff_at: new Date(Date.now() - 45 * 60_000).toISOString(),
    }),
    makeIssueSummary({
      repo: "octo/demo",
      issue_number: 77,
      issue_trace_id: "trace-77",
      status: "awaiting_review",
      owner_agent: "octo-agent-alejandro[bot]",
      pr_number: 88,
      pr_opened_at: new Date(Date.now() - 20 * 60_000).toISOString(),
    }),
    makeIssueSummary({
      repo: "octo/demo",
      issue_number: 79,
      issue_trace_id: "trace-79",
      status: "escalated",
      owner_agent: null,
      pr_number: null,
      escalation_count: 2,
      handoff_at: new Date(Date.now() - 90 * 60_000).toISOString(),
    }),
    makeIssueSummary({
      repo: "timfpark/fabrica",
      issue_number: 100,
      issue_trace_id: "trace-100",
      status: "merged",
      owner_agent: "octo-agent-alejandro[bot]",
    }),
  ];

  const resolveFixture = (fixture: unknown): Promise<Response> => {
    if (fixture instanceof Error) {
      return Promise.reject(fixture);
    }
    if (typeof fixture === "number") {
      return Promise.resolve(new Response("error", { status: fixture }));
    }
    return Promise.resolve(
      new Response(JSON.stringify(fixture), {
        status: 200,
        headers: { "Content-Type": "application/json" },
      }),
    );
  };

  const spy = vi
    .spyOn(globalThis, "fetch")
    .mockImplementation((input: string | URL | Request, init?: RequestInit) => {
      const url =
        typeof input === "string"
          ? input
          : input instanceof URL
            ? input.toString()
            : input.url;
      const method =
        init?.method ?? (input instanceof Request ? input.method : "GET");
      requestedUrls.push(url);
      methodsUsed.push(method.toUpperCase());

      if (url.includes("/v1/health")) {
        return resolveFixture(makeHealth());
      }
      if (url.includes("/v1/kpis/summary")) {
        return resolveFixture(summaryFixture);
      }
      if (url.includes("/v1/fleet/agents")) {
        return resolveFixture(fleetFixture);
      }
      if (url.includes("/v1/locks/health")) {
        return resolveFixture(locksFixture);
      }
      if (url.includes("/v1/issues")) {
        const parsedUrl = new URL(url, "http://127.0.0.1:5180");
        if (fixtures.issuesHandler !== undefined) {
          return resolveFixture(fixtures.issuesHandler(parsedUrl));
        }
        if (
          issuesFixture instanceof Error ||
          typeof issuesFixture === "number"
        ) {
          return resolveFixture(issuesFixture);
        }
        const statusParam = parsedUrl.searchParams.get("status");
        const repoParam = parsedUrl.searchParams.get("repo");
        const filtered = issuesFixture.filter((item) => {
          if (statusParam !== null && item.status !== statusParam) {
            return false;
          }
          if (repoParam !== null && item.repo !== repoParam) {
            return false;
          }
          return true;
        });
        const payload: IssuesListResponse = {
          issues: filtered,
          next_cursor: null,
        };
        return resolveFixture(payload);
      }

      return Promise.resolve(new Response("{}", { status: 404 }));
    });

  return { spy, requestedUrls, methodsUsed };
}

describe("BacklogPage (/backlog)", () => {
  afterEach(() => {
    vi.useRealTimers();
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  it("renders All repositories CONWIP grouping, per-agent slots, queue table, and integrity/lock diagnostics", async () => {
    const { requestedUrls, methodsUsed } = stubBacklogFetch();

    const { container } = render(
      <MemoryRouter initialEntries={["/backlog"]}>
        <App streamStatus="live" />
      </MemoryRouter>,
    );

    expect(
      screen.getByRole("heading", { name: "Backlog & CONWIP" }),
    ).toBeInTheDocument();

    // Summary metrics cards
    await waitFor(() => {
      expect(screen.getByTestId("backlog-active-conwip")).toHaveTextContent(
        "4",
      );
    });
    expect(screen.getByTestId("backlog-active-slots")).toHaveTextContent("2");
    expect(screen.getByTestId("backlog-in-flight-count")).toHaveTextContent(
      "2",
    );
    expect(screen.getByTestId("backlog-handoff-count")).toHaveTextContent("2");
    expect(screen.getByTestId("backlog-anomalies-total")).toHaveTextContent(
      "3",
    );
    expect(screen.getByTestId("backlog-lock-contention")).toHaveTextContent(
      "11.9%",
    );

    // Per-repository CONWIP grouping table in All repositories mode
    const repoTable = screen.getByRole("table", {
      name: "Active CONWIP counts grouped by repository",
    });
    expect(within(repoTable).getByText("timfpark/fabrica")).toBeInTheDocument();
    expect(within(repoTable).getByText("octo/demo")).toBeInTheDocument();
    expect(
      screen.getByText(/limits\.max_active_backlog_items/),
    ).toBeInTheDocument();

    // Per-agent active slot breakdown with percent-encoded [bot] route
    const agentTable = screen.getByRole("table", {
      name: "Per-agent active slot breakdown",
    });
    const alejandroLink = within(agentTable).getByRole("link", {
      name: "octo-agent-alejandro[bot]",
    });
    expect(alejandroLink).toHaveAttribute(
      "href",
      "/agents/octo-agent-alejandro%5Bbot%5D",
    );
    expect(
      within(agentTable).getByRole("link", { name: "octo-agent-beatriz[bot]" }),
    ).toHaveAttribute("href", "/agents/octo-agent-beatriz%5Bbot%5D");

    // In-flight & human-handoff queue table (excludes merged #100)
    const queueTable = screen.getByRole("table", {
      name: "In-flight and human-handoff issue queue",
    });
    expect(
      within(queueTable).getByRole("columnheader", { name: "Repository" }),
    ).toBeInTheDocument();
    expect(
      within(queueTable).getByRole("link", { name: "#151" }),
    ).toHaveAttribute("href", "/issues/151?repo=timfpark%2Ffabrica");
    expect(
      within(queueTable).getByRole("link", { name: "#149" }),
    ).toHaveAttribute("href", "/issues/149?repo=timfpark%2Ffabrica");
    expect(
      within(queueTable).getByRole("link", { name: "#77" }),
    ).toHaveAttribute("href", "/issues/77?repo=octo%2Fdemo");
    expect(
      within(queueTable).getByRole("link", { name: "#79" }),
    ).toHaveAttribute("href", "/issues/79?repo=octo%2Fdemo");
    expect(
      within(queueTable).queryByRole("link", { name: "#100" }),
    ).not.toBeInTheDocument();

    // Status labels and elapsed wait sublabels
    expect(within(queueTable).getByText("In Progress")).toBeInTheDocument();
    expect(within(queueTable).getByText("Awaiting Review")).toBeInTheDocument();
    expect(
      within(queueTable).getByText("Awaiting Human Merge"),
    ).toBeInTheDocument();
    expect(within(queueTable).getAllByText("Escalated").length).toBeGreaterThan(
      0,
    );
    expect(within(queueTable).getByText("2 esc")).toBeInTheDocument();
    expect(within(queueTable).getByText("Unassigned")).toBeInTheDocument();

    // Validated external GitHub issue & PR links
    const prLink = within(queueTable).getByRole("link", { name: "PR #204" });
    expect(prLink).toHaveAttribute(
      "href",
      "https://github.com/timfpark/fabrica/pull/204",
    );
    expect(prLink).toHaveAttribute("target", "_blank");
    expect(prLink).toHaveAttribute("rel", "noopener noreferrer");

    // Backlog integrity & lock health panel
    expect(screen.getByTestId("backlog-row-malformed-count")).toHaveTextContent(
      "2",
    );
    expect(
      screen.getByTestId("backlog-prerequisite-anomaly-count"),
    ).toHaveTextContent("1");
    const lockTable = screen.getByRole("table", {
      name: "Backlog lock wait and hold duration percentiles",
    });
    expect(within(lockTable).getByText("450ms")).toBeInTheDocument();
    expect(within(lockTable).getByText("1.8s")).toBeInTheDocument();
    expect(within(lockTable).getByText("950ms")).toBeInTheDocument();
    expect(within(lockTable).getByText("3.1s")).toBeInTheDocument();

    // Operator remediation guidance with zero write controls
    const guidance = screen.getByTestId("backlog-remediation-guidance");
    expect(guidance).toHaveTextContent(/GitHub Issues/);
    expect(guidance).toHaveTextContent(/\.\/tools\/backlog-lock/);
    expect(container.querySelectorAll("form")).toHaveLength(0);
    expect(methodsUsed.every((m) => m === "GET")).toBe(true);
    expect(requestedUrls.some((u) => u.includes("/v1/kpis/summary"))).toBe(
      true,
    );
    expect(requestedUrls.some((u) => u.includes("/v1/locks/health"))).toBe(
      true,
    );

    // Strict CSP invariant: zero inline styles
    expect(container.querySelectorAll("[style]")).toHaveLength(0);
  });

  it("scopes requests to a single repository and hides the queue Repository column", async () => {
    const { requestedUrls } = stubBacklogFetch({
      fleet: {
        agents: [
          makeFleetAgent({
            repo: "timfpark/fabrica",
            agent: "octo-agent-alejandro[bot]",
            active_issue_count: 1,
            issue_number: 151,
          }),
        ],
      },
    });

    render(
      <MemoryRouter initialEntries={["/backlog?repo=timfpark/fabrica"]}>
        <App streamStatus="live" />
      </MemoryRouter>,
    );

    const queueTable = await screen.findByRole("table", {
      name: "In-flight and human-handoff issue queue",
    });
    expect(
      within(queueTable).queryByRole("columnheader", { name: "Repository" }),
    ).not.toBeInTheDocument();
    expect(
      within(queueTable).getByRole("link", { name: "#151" }),
    ).toBeInTheDocument();
    expect(
      within(queueTable).queryByRole("link", { name: "#77" }),
    ).not.toBeInTheDocument();

    // Remediation panel links directly to GitHub Issues for the selected repo
    const guidance = screen.getByTestId("backlog-remediation-guidance");
    const ghLink = within(guidance).getByRole("link", {
      name: "GitHub Issues",
    });
    expect(ghLink).toHaveAttribute(
      "href",
      "https://github.com/timfpark/fabrica",
    );
    expect(ghLink).toHaveAttribute("target", "_blank");
    expect(ghLink).toHaveAttribute("rel", "noopener noreferrer");

    const kpiUrls = requestedUrls.filter((u) => u.includes("/v1/kpis/summary"));
    expect(kpiUrls.length).toBeGreaterThan(0);
    expect(kpiUrls.every((u) => u.includes("repo=timfpark%2Ffabrica"))).toBe(
      true,
    );
  });

  it("renders untrusted telemetry strings safely as inert text without XSS or javascript: URLs", async () => {
    const xssAgent = '<script>alert("xss")</script>[bot]';
    const badRepo = "javascript:alert(1)";

    stubBacklogFetch({
      fleet: {
        agents: [
          makeFleetAgent({
            repo: badRepo,
            agent: xssAgent,
            active_issue_count: 1,
            issue_number: 99,
          }),
        ],
      },
      issues: [
        makeIssueSummary({
          repo: badRepo,
          issue_number: 99,
          issue_trace_id: "trace-xss-99",
          status: "escalated",
          owner_agent: xssAgent,
          pr_number: 101,
        }),
      ],
    });

    const { container } = render(
      <MemoryRouter initialEntries={["/backlog"]}>
        <App streamStatus="live" />
      </MemoryRouter>,
    );

    await waitFor(() => {
      expect(screen.getAllByText(xssAgent).length).toBeGreaterThan(0);
    });

    expect(container.querySelectorAll("script")).toHaveLength(0);
    expect(container.querySelectorAll("[style]")).toHaveLength(0);
    const links = Array.from(container.querySelectorAll("a"));
    expect(
      links.some((a) =>
        (a.getAttribute("href") ?? "").toLowerCase().startsWith("javascript:"),
      ),
    ).toBe(false);
  });

  it("renders clean empty states when no active work or agents are present", async () => {
    stubBacklogFetch({
      summary: makeKpisSummary({
        active_conwip: 0,
        backlog_row_malformed_count: 0,
        backlog_prerequisite_anomaly_count: 0,
      }),
      fleet: { agents: [] },
      issues: [],
      locks: makeLocksHealth({
        acquisitions: 0,
        contention_events: 0,
        contention_rate: 0,
        stale_locks_deleted: 0,
        acquire_exhausted_count: 0,
        conflict_retries: 0,
      }),
    });

    render(
      <MemoryRouter initialEntries={["/backlog"]}>
        <App streamStatus="live" />
      </MemoryRouter>,
    );

    expect(
      await screen.findByText("No active repository CONWIP data"),
    ).toBeInTheDocument();
    expect(screen.getByText("No agents reporting")).toBeInTheDocument();
    expect(screen.getByText("Queue is clear")).toBeInTheDocument();
  });

  it("handles partial and total endpoint failures with retry recovery", async () => {
    const { spy } = stubBacklogFetch({
      locks: 503,
    });

    render(
      <MemoryRouter initialEntries={["/backlog"]}>
        <App streamStatus="live" />
      </MemoryRouter>,
    );

    // Other panels still render while lock health shows an inline error
    await waitFor(() => {
      expect(screen.getByTestId("backlog-active-conwip")).toHaveTextContent(
        "4",
      );
    });
    expect(screen.getByText("Unable to load lock health")).toBeInTheDocument();

    const callsBeforeRetry = spy.mock.calls.length;
    fireEvent.click(screen.getByRole("button", { name: "Retry" }));
    await waitFor(() => {
      expect(spy.mock.calls.length).toBeGreaterThan(callsBeforeRetry);
    });
  });

  it("renders a full-page error state when all backlog endpoints fail", async () => {
    stubBacklogFetch({
      summary: new Error("down"),
      fleet: new Error("down"),
      locks: new Error("down"),
      issues: new Error("down"),
    });

    render(
      <MemoryRouter initialEntries={["/backlog"]}>
        <App streamStatus="live" />
      </MemoryRouter>,
    );

    expect(
      await screen.findByText("Unable to load backlog telemetry"),
    ).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Retry" })).toBeInTheDocument();
  });

  it("recomputes rolling preset timeBounds on time-windowed Backlog endpoints on poll refresh", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-12-13T10:00:00.000Z"));
    vi.stubGlobal("EventSource", undefined);

    const { requestedUrls } = stubBacklogFetch();

    render(
      <MemoryRouter initialEntries={["/backlog?window=24h"]}>
        <App />
      </MemoryRouter>,
    );

    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });
    // Slow poll interval on /backlog is 60s.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(60_000);
    });

    for (const endpoint of ["/v1/kpis/summary", "/v1/locks/health"]) {
      const bounds = requestedUrls
        .filter((url) => url.includes(endpoint))
        .map((url) => {
          const parsed = new URL(url, "http://127.0.0.1:5180");
          return {
            from: parsed.searchParams.get("from"),
            to: parsed.searchParams.get("to"),
          };
        });
      expect(bounds).toEqual([
        {
          from: "2026-12-12T10:00:00.000Z",
          to: "2026-12-13T10:00:00.000Z",
        },
        {
          from: "2026-12-12T10:01:00.000Z",
          to: "2026-12-13T10:01:00.000Z",
        },
      ]);
    }

    // Active-queue /v1/issues requests continue to omit from/to across both initial mount and poll.
    const issueBounds = requestedUrls
      .filter((url) => url.includes("/v1/issues"))
      .map((url) => {
        const parsed = new URL(url, "http://127.0.0.1:5180");
        return {
          from: parsed.searchParams.get("from"),
          to: parsed.searchParams.get("to"),
        };
      });
    expect(issueBounds).toEqual(Array(8).fill({ from: null, to: null }));
  });

  it("keeps explicit custom timeBounds fixed on time-windowed Backlog endpoints on poll refresh", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-12-13T10:00:00.000Z"));
    vi.stubGlobal("EventSource", undefined);

    const { requestedUrls } = stubBacklogFetch();

    render(
      <MemoryRouter
        initialEntries={[
          "/backlog?from=2026-12-10T00:00:00Z&to=2026-12-12T00:00:00Z",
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

    const expected = {
      from: "2026-12-10T00:00:00Z",
      to: "2026-12-12T00:00:00Z",
    };

    for (const endpoint of ["/v1/kpis/summary", "/v1/locks/health"]) {
      const bounds = requestedUrls
        .filter((url) => url.includes(endpoint))
        .map((url) => {
          const parsed = new URL(url, "http://127.0.0.1:5180");
          return {
            from: parsed.searchParams.get("from"),
            to: parsed.searchParams.get("to"),
          };
        });
      expect(bounds).toEqual([expected, expected]);
    }

    const issueBounds = requestedUrls
      .filter((url) => url.includes("/v1/issues"))
      .map((url) => {
        const parsed = new URL(url, "http://127.0.0.1:5180");
        return {
          from: parsed.searchParams.get("from"),
          to: parsed.searchParams.get("to"),
        };
      });
    expect(issueBounds).toEqual(Array(8).fill({ from: null, to: null }));
  });

  it("omits from/to on /v1/issues queue requests while preserving them on time-windowed KPI and lock queries", async () => {
    const staleUpdatedAt = new Date(
      Date.now() - 72 * 60 * 60_000,
    ).toISOString();
    const { requestedUrls } = stubBacklogFetch({
      issues: [
        makeIssueSummary({
          repo: "timfpark/fabrica",
          issue_number: 301,
          issue_trace_id: "trace-stale-301",
          status: "awaiting_human_merge",
          handoff_at: staleUpdatedAt,
          updated_at: staleUpdatedAt,
        }),
      ],
    });

    render(
      <MemoryRouter initialEntries={["/backlog?window=24h"]}>
        <App streamStatus="live" />
      </MemoryRouter>,
    );

    const queueTable = await screen.findByRole("table", {
      name: "In-flight and human-handoff issue queue",
    });
    expect(
      within(queueTable).getByRole("link", { name: "#301" }),
    ).toBeInTheDocument();
    expect(screen.getByTestId("backlog-handoff-count")).toHaveTextContent("1");

    const issueUrls = requestedUrls
      .filter((u) => u.includes("/v1/issues"))
      .map((u) => new URL(u, "http://127.0.0.1:5180"));
    expect(issueUrls).toHaveLength(4);
    for (const parsed of issueUrls) {
      expect(parsed.searchParams.has("from")).toBe(false);
      expect(parsed.searchParams.has("to")).toBe(false);
      expect(parsed.searchParams.get("limit")).toBe("50");
    }

    const kpiUrls = requestedUrls
      .filter((u) => u.includes("/v1/kpis/summary"))
      .map((u) => new URL(u, "http://127.0.0.1:5180"));
    expect(kpiUrls.length).toBeGreaterThan(0);
    for (const parsed of kpiUrls) {
      expect(parsed.searchParams.has("from")).toBe(true);
      expect(parsed.searchParams.has("to")).toBe(true);
    }

    const lockUrls = requestedUrls
      .filter((u) => u.includes("/v1/locks/health"))
      .map((u) => new URL(u, "http://127.0.0.1:5180"));
    expect(lockUrls.length).toBeGreaterThan(0);
    for (const parsed of lockUrls) {
      expect(parsed.searchParams.has("from")).toBe(true);
      expect(parsed.searchParams.has("to")).toBe(true);
    }
  });

  it("paginates through next_cursor within the bounded cap without showing a truncation banner", async () => {
    const requestedCursors: Array<string | null> = [];
    stubBacklogFetch({
      issuesHandler: (parsedUrl) => {
        const status = parsedUrl.searchParams.get("status");
        const cursor = parsedUrl.searchParams.get("cursor");
        if (status === "in_progress") {
          requestedCursors.push(cursor);
          if (cursor === null) {
            return {
              issues: [
                makeIssueSummary({
                  repo: "timfpark/fabrica",
                  issue_number: 401,
                  issue_trace_id: "trace-401",
                  status: "in_progress",
                }),
              ],
              next_cursor: "cursor-page-2",
            };
          }
          if (cursor === "cursor-page-2") {
            return {
              issues: [
                makeIssueSummary({
                  repo: "octo/demo",
                  issue_number: 402,
                  issue_trace_id: "trace-402",
                  status: "in_progress",
                }),
              ],
              next_cursor: null,
            };
          }
        }
        return { issues: [], next_cursor: null };
      },
    });

    render(
      <MemoryRouter initialEntries={["/backlog"]}>
        <App streamStatus="live" />
      </MemoryRouter>,
    );

    const queueTable = await screen.findByRole("table", {
      name: "In-flight and human-handoff issue queue",
    });
    expect(
      within(queueTable).getByRole("link", { name: "#401" }),
    ).toBeInTheDocument();
    expect(
      within(queueTable).getByRole("link", { name: "#402" }),
    ).toBeInTheDocument();
    expect(requestedCursors).toEqual([null, "cursor-page-2"]);
    expect(screen.getByTestId("backlog-in-flight-count")).toHaveTextContent(
      "2",
    );
    expect(screen.getByTestId("backlog-in-flight-count")).not.toHaveTextContent(
      "2+",
    );
    expect(
      screen.queryByTestId("backlog-queue-truncation-banner"),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByTestId("backlog-conwip-truncation-banner"),
    ).not.toBeInTheDocument();
  });

  it("stops at 4 pages per status and renders truncation banners on queue and affected counts when next_cursor remains non-null", async () => {
    const handoffCursors: Array<string | null> = [];
    stubBacklogFetch({
      issuesHandler: (parsedUrl) => {
        const status = parsedUrl.searchParams.get("status");
        const cursor = parsedUrl.searchParams.get("cursor");
        if (status === "awaiting_human_merge") {
          handoffCursors.push(cursor);
          const pageNum =
            cursor === null
              ? 1
              : Number.parseInt(cursor.replace("hm-p", ""), 10);
          return {
            issues: [
              makeIssueSummary({
                repo: "timfpark/fabrica",
                issue_number: 500 + pageNum,
                issue_trace_id: `trace-500-${pageNum}`,
                status: "awaiting_human_merge",
              }),
            ],
            next_cursor: `hm-p${pageNum + 1}`,
          };
        }
        if (status === "in_progress") {
          return {
            issues: [
              makeIssueSummary({
                repo: "timfpark/fabrica",
                issue_number: 601,
                issue_trace_id: "trace-601",
                status: "in_progress",
              }),
            ],
            next_cursor: null,
          };
        }
        return { issues: [], next_cursor: null };
      },
    });

    const { container } = render(
      <MemoryRouter initialEntries={["/backlog"]}>
        <App streamStatus="live" />
      </MemoryRouter>,
    );

    const queueBanner = await screen.findByTestId(
      "backlog-queue-truncation-banner",
    );
    expect(queueBanner).toHaveTextContent(
      /Issue queue truncated at pagination cap/,
    );
    expect(queueBanner).toHaveTextContent(/200 items \(4 pages\)/);
    expect(queueBanner).toHaveTextContent(/Awaiting Human Merge/);

    // Bounded cap enforced: exactly 4 pages requested, never requesting hm-p5
    expect(handoffCursors).toEqual([null, "hm-p2", "hm-p3", "hm-p4"]);

    // All 4 pages' items + the in_progress item are merged in the queue table
    const queueTable = screen.getByRole("table", {
      name: "In-flight and human-handoff issue queue",
    });
    expect(
      within(queueTable).getByRole("link", { name: "#501" }),
    ).toBeInTheDocument();
    expect(
      within(queueTable).getByRole("link", { name: "#504" }),
    ).toBeInTheDocument();
    expect(
      within(queueTable).getByRole("link", { name: "#601" }),
    ).toBeInTheDocument();

    // Affected Human Handoff card shows lower-bound indicator, unaffected In-Flight card does not
    const handoffCard = screen.getByTestId("backlog-handoff-count");
    expect(handoffCard).toHaveTextContent("4+");
    expect(handoffCard).toHaveTextContent(/truncated/i);

    const inFlightCard = screen.getByTestId("backlog-in-flight-count");
    expect(inFlightCard).toHaveTextContent("1");
    expect(inFlightCard).not.toHaveTextContent("1+");
    expect(inFlightCard).not.toHaveTextContent(/truncated/i);

    // Queue badge and repository CONWIP panel also flag truncation
    expect(screen.getByTestId("backlog-queue-count-badge")).toHaveTextContent(
      "5+ items (truncated)",
    );
    const conwipBanner = screen.getByTestId("backlog-conwip-truncation-banner");
    expect(conwipBanner).toHaveTextContent(/Human Handoff/);
    expect(conwipBanner).toHaveTextContent(/Awaiting Human Merge/);

    // Strict CSP invariant: zero inline styles
    expect(container.querySelectorAll("[style]")).toHaveLength(0);
  });

  it("stops safely and flags truncation if the server repeats a pagination cursor", async () => {
    const inProgressCursors: Array<string | null> = [];
    stubBacklogFetch({
      issuesHandler: (parsedUrl) => {
        const status = parsedUrl.searchParams.get("status");
        const cursor = parsedUrl.searchParams.get("cursor");
        if (status === "in_progress") {
          inProgressCursors.push(cursor);
          return {
            issues: [
              makeIssueSummary({
                repo: "timfpark/fabrica",
                issue_number: 701,
                issue_trace_id: "trace-701",
                status: "in_progress",
              }),
            ],
            next_cursor: "stuck-cursor",
          };
        }
        return { issues: [], next_cursor: null };
      },
    });

    render(
      <MemoryRouter initialEntries={["/backlog"]}>
        <App streamStatus="live" />
      </MemoryRouter>,
    );

    const queueBanner = await screen.findByTestId(
      "backlog-queue-truncation-banner",
    );
    expect(queueBanner).toHaveTextContent(/In Progress/);
    expect(inProgressCursors).toEqual([null, "stuck-cursor"]);
    expect(screen.getByTestId("backlog-in-flight-count")).toHaveTextContent(
      "1+",
    );
    expect(screen.getByTestId("backlog-handoff-count")).not.toHaveTextContent(
      "+",
    );
  });
});
