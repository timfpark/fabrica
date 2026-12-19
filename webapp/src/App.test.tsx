import {
  act,
  fireEvent,
  render,
  screen,
  waitFor,
} from "@testing-library/react";
import { MemoryRouter, useLocation, useNavigate } from "react-router";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { components } from "./api/client";
import {
  EVENT_SOURCE_CLOSED,
  EVENT_SOURCE_CONNECTING,
  EVENT_SOURCE_OPEN,
  SSE_EVENT_FLEET_UPDATED,
} from "./api/stream";
import { App } from "./App";

type HealthResponse = components["schemas"]["HealthResponse"];
type FleetAgentsResponse = components["schemas"]["FleetAgentsResponse"];

class StubEventSource {
  static instances: StubEventSource[] = [];
  static autoOpen = true;

  readonly url: string;
  readyState: number = EVENT_SOURCE_CONNECTING;
  closed = false;
  private readonly listeners = new Map<
    string,
    Set<EventListenerOrEventListenerObject>
  >();

  constructor(url: string) {
    this.url = url;
    StubEventSource.instances.push(this);
    if (StubEventSource.autoOpen) {
      queueMicrotask(() => {
        if (!this.closed) {
          this.emitOpen();
        }
      });
    }
  }

  addEventListener(
    type: string,
    listener: EventListenerOrEventListenerObject,
  ): void {
    const set = this.listeners.get(type) ?? new Set();
    set.add(listener);
    this.listeners.set(type, set);
  }

  removeEventListener(
    type: string,
    listener: EventListenerOrEventListenerObject,
  ): void {
    this.listeners.get(type)?.delete(listener);
  }

  close(): void {
    this.closed = true;
    this.readyState = EVENT_SOURCE_CLOSED;
  }

  emitOpen(): void {
    this.readyState = EVENT_SOURCE_OPEN;
    this.dispatch("open", new Event("open"));
  }

  emitError(nextReadyState: number = EVENT_SOURCE_CLOSED): void {
    this.readyState = nextReadyState;
    this.dispatch("error", new Event("error"));
  }

  emitNamedEvent(
    type: string,
    payload: unknown,
    lastEventId: string = "",
  ): void {
    const event = new MessageEvent(type, {
      data: JSON.stringify(payload),
      lastEventId,
    });
    this.dispatch(type, event);
  }

  private dispatch(type: string, event: Event): void {
    const set = this.listeners.get(type);
    if (set === undefined) {
      return;
    }
    for (const listener of set) {
      if (typeof listener === "function") {
        listener(event);
      } else {
        listener.handleEvent(event);
      }
    }
  }
}

function makeFreshHealth(
  overrides: Partial<HealthResponse> = {},
): HealthResponse {
  const recentIso = new Date(Date.now() - 30_000).toISOString();
  return {
    status: "ok",
    storage_backend: "sqlite",
    schema_version: 1,
    repo_sync: [
      { repo: "timfpark/fabrica", last_synced_at: recentIso },
      { repo: "octo/demo", last_synced_at: recentIso },
    ],
    ...overrides,
  };
}

function makeFleetAgents(
  agents: FleetAgentsResponse["agents"] = [],
): FleetAgentsResponse {
  return { agents };
}

function makeAgentEntry(
  overrides: Partial<FleetAgentsResponse["agents"][number]> = {},
): FleetAgentsResponse["agents"][number] {
  return {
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
    ...overrides,
  };
}

function stubTelemetryFetch(
  healthPayload: HealthResponse | Error,
  fleetPayload: FleetAgentsResponse = makeFleetAgents([makeAgentEntry()]),
) {
  return vi
    .spyOn(globalThis, "fetch")
    .mockImplementation((input: string | URL | Request) => {
      const url =
        typeof input === "string"
          ? input
          : input instanceof URL
            ? input.toString()
            : input.url;

      if (url.includes("/v1/health")) {
        if (healthPayload instanceof Error) {
          return Promise.reject(healthPayload);
        }
        return Promise.resolve(
          new Response(JSON.stringify(healthPayload), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );
      }

      if (url.includes("/v1/fleet/agents")) {
        return Promise.resolve(
          new Response(JSON.stringify(fleetPayload), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );
      }

      if (url.includes("/v1/agents/") && url.includes("/activity")) {
        const firstAgent = fleetPayload.agents[0] ?? makeAgentEntry();
        const activityPayload: components["schemas"]["AgentActivityResponse"] =
          {
            agent: firstAgent.agent,
            overall_status: firstAgent.status,
            fleet_states: [firstAgent],
            totals: {
              authored_issues: 2,
              merged_prs: 2,
              reviews_submitted: 3,
              escalations: 0,
              active_execution_ms: 120_000,
              total_ai_credits: 1.5,
              total_input_tokens: 10_000,
              total_output_tokens: 2_500,
            },
            repos: [],
            recent_issues: [],
            recent_events: [],
            next_cursor: null,
          };
        return Promise.resolve(
          new Response(JSON.stringify(activityPayload), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );
      }

      if (url.includes("/v1/agents")) {
        const rosterPayload: components["schemas"]["AgentsSummaryResponse"] = {
          agents: fleetPayload.agents.map((entry) => ({
            agent: entry.agent,
            overall_status: entry.status,
            repos: [entry.repo],
            active_issue_count: entry.active_issue_count,
            authored_issues: 2,
            merged_prs: 2,
            reviews_submitted: 3,
            escalations: 0,
            total_ai_credits: 1.5,
            last_seen_at: entry.last_seen_at,
          })),
        };
        return Promise.resolve(
          new Response(JSON.stringify(rosterPayload), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );
      }

      if (url.includes("/v1/kpis/summary")) {
        const emptyDist: components["schemas"]["DurationDistribution"] = {
          count: 0,
          mean_ms: null,
          p50_ms: null,
          p90_ms: null,
          p95_ms: null,
        };
        const kpisPayload: components["schemas"]["KpisSummaryResponse"] = {
          merged_prs: 0,
          human_merged_prs: 0,
          active_conwip: 0,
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
          total_ai_credits: 0,
          credits_per_merge: null,
          tokens_per_merge: null,
          backlog_row_malformed_count: 0,
          backlog_prerequisite_anomaly_count: 0,
        };
        return Promise.resolve(
          new Response(JSON.stringify(kpisPayload), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );
      }

      if (url.includes("/v1/issues/") && url.includes("/timeline")) {
        const timelinePayload: components["schemas"]["IssueTimelineResponse"] =
          {
            summary: {
              repo: "timfpark/fabrica",
              issue_number: 42,
              issue_trace_id: "trace-timfpark-fabrica-42",
              status: "in_progress",
              owner_agent: "octo-agent-alejandro[bot]",
              pr_number: 108,
              lead_time_ms: 900_000,
              cycle_time_ms: 600_000,
              pre_claim_triage_wait_ms: 60_000,
              pre_claim_backlog_wait_ms: 240_000,
              active_agent_execution_ms: 300_000,
              remote_ci_wait_ms: 120_000,
              peer_review_queue_wait_ms: 120_000,
              human_wait_ms: 60_000,
              unattributed_gap_ms: 0,
              rework_ms: 0,
              review_rounds: 1,
              rework_rounds: 0,
              escalation_count: 0,
              total_ai_credits: 1.25,
              total_input_tokens: 8_000,
              total_output_tokens: 2_000,
              updated_at: new Date().toISOString(),
            },
            phase_spans: [],
            stage_breakdown: [],
            entries: [],
          };
        return Promise.resolve(
          new Response(JSON.stringify(timelinePayload), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );
      }

      if (url.includes("/v1/issues")) {
        const issuesPayload: components["schemas"]["IssuesListResponse"] = {
          issues: [],
          next_cursor: null,
        };
        return Promise.resolve(
          new Response(JSON.stringify(issuesPayload), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );
      }

      if (url.includes("/v1/kpis/active-throughput")) {
        return Promise.resolve(
          Response.json({
            bucket: "hour",
            from: "2026-12-12T00:00:00Z",
            to: "2026-12-13T00:00:00Z",
            observed_at: "2026-12-13T00:00:00Z",
            evaluated: 0,
            truncated: false,
            buckets: [],
            contributors: [],
          } satisfies components["schemas"]["ActiveThroughputSeries"]),
        );
      }

      if (url.includes("/v1/kpis/throughput")) {
        const throughputPayload: components["schemas"]["ThroughputSeriesResponse"] =
          {
            bucket: "hour",
            from: "2026-12-12T00:00:00Z",
            to: "2026-12-13T00:00:00Z",
            total_merged_prs: 0,
            total_autonomous_merged_prs: 0,
            total_human_merged_prs: 0,
            rate_per_bucket: 0,
            autonomous_rate_per_bucket: 0,
            human_rate_per_bucket: 0,
            buckets: [],
          };
        return Promise.resolve(
          new Response(JSON.stringify(throughputPayload), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );
      }

      if (url.includes("/v1/reviews/effectiveness")) {
        const reviewsPayload: components["schemas"]["ReviewsEffectivenessResponse"] =
          {
            groups: [],
          };
        return Promise.resolve(
          new Response(JSON.stringify(reviewsPayload), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );
      }

      if (url.includes("/v1/baselines/ci")) {
        const ciPayload: components["schemas"]["CiBaselinesResponse"] = {
          groups: [],
        };
        return Promise.resolve(
          new Response(JSON.stringify(ciPayload), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );
      }

      return Promise.resolve(new Response("{}", { status: 404 }));
    });
}

function LocationProbe() {
  const location = useLocation();
  return (
    <output data-testid="location-probe">
      {`${location.pathname}${location.search}`}
    </output>
  );
}

function HistoryBackButton() {
  const navigate = useNavigate();
  return (
    <button
      type="button"
      onClick={() => {
        void navigate(-1);
      }}
    >
      Go back
    </button>
  );
}

describe("Observability App shell", () => {
  beforeEach(() => {
    StubEventSource.instances = [];
    StubEventSource.autoOpen = true;
    vi.stubGlobal("EventSource", StubEventSource);
  });

  afterEach(() => {
    vi.unstubAllGlobals();
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  it("renders two-tier top chrome, active tab state, and zero inline styles", async () => {
    stubTelemetryFetch(makeFreshHealth());

    const { container } = render(
      <MemoryRouter initialEntries={["/"]}>
        <App />
      </MemoryRouter>,
    );

    expect(
      screen.getByRole("heading", { name: "Live Agent Fleet" }),
    ).toBeInTheDocument();
    expect(screen.getByRole("link", { name: "Fleet" })).toHaveAttribute(
      "aria-current",
      "page",
    );
    expect(screen.getByRole("link", { name: "Agents" })).not.toHaveAttribute(
      "aria-current",
    );
    expect(
      screen.getByRole("link", { name: "Factory Metrics" }),
    ).toHaveAttribute("href", "/kpis");
    expect(screen.getByRole("link", { name: "Issues" })).toBeInTheDocument();
    expect(
      screen.queryByRole("link", { name: "KPIs" }),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole("link", { name: "Backlog" }),
    ).not.toBeInTheDocument();

    await waitFor(() => {
      expect(screen.getByText("sqlite")).toBeInTheDocument();
      expect(screen.getByText("Live")).toBeInTheDocument();
    });
    expect(screen.queryByText(/Telemetry attention:/)).not.toBeInTheDocument();
    expect(container.querySelectorAll("[style]")).toHaveLength(0);
  });

  it("synchronizes repo, agent, preset, and custom RFC 3339 time-window filters with the URL", async () => {
    stubTelemetryFetch(makeFreshHealth());

    render(
      <MemoryRouter initialEntries={["/"]}>
        <App />
        <LocationProbe />
      </MemoryRouter>,
    );

    await waitFor(() => {
      expect(
        screen.getByRole("option", { name: "timfpark/fabrica" }),
      ).toBeInTheDocument();
    });

    fireEvent.change(screen.getByLabelText("Repository"), {
      target: { value: "timfpark/fabrica" },
    });
    expect(screen.getByTestId("location-probe")).toHaveTextContent(
      "/?repo=timfpark%2Ffabrica",
    );

    fireEvent.change(screen.getByLabelText("Agent"), {
      target: { value: "octo-agent-alejandro[bot]" },
    });
    expect(screen.getByTestId("location-probe")).toHaveTextContent(
      "/?repo=timfpark%2Ffabrica&agent=octo-agent-alejandro%5Bbot%5D",
    );

    fireEvent.click(screen.getByRole("button", { name: "7d" }));
    expect(screen.getByTestId("location-probe")).toHaveTextContent(
      "/?repo=timfpark%2Ffabrica&agent=octo-agent-alejandro%5Bbot%5D&window=7d",
    );

    fireEvent.click(screen.getByRole("button", { name: "Custom" }));
    fireEvent.change(screen.getByLabelText("From"), {
      target: { value: "not-rfc3339" },
    });
    fireEvent.click(screen.getByRole("button", { name: "Apply" }));
    expect(screen.getByRole("alert")).toHaveTextContent(/RFC 3339/);

    fireEvent.change(screen.getByLabelText("From"), {
      target: { value: "2026-12-10T00:00:00Z" },
    });
    fireEvent.change(screen.getByLabelText("To"), {
      target: { value: "2026-12-12T00:00:00Z" },
    });
    fireEvent.click(screen.getByRole("button", { name: "Apply" }));

    expect(screen.getByTestId("location-probe")).toHaveTextContent(
      "/?repo=timfpark%2Ffabrica&agent=octo-agent-alejandro%5Bbot%5D&from=2026-12-10T00%3A00%3A00Z&to=2026-12-12T00%3A00%3A00Z",
    );
  });

  it("routes percent-encoded [bot] agent links and deep-linked issue pages safely", async () => {
    stubTelemetryFetch(makeFreshHealth());

    render(
      <MemoryRouter initialEntries={["/agents"]}>
        <App />
        <LocationProbe />
      </MemoryRouter>,
    );

    expect(screen.getByRole("link", { name: "Agents" })).toHaveAttribute(
      "aria-current",
      "page",
    );
    expect(screen.queryByLabelText("Agent")).not.toBeInTheDocument();

    const agentLink = await screen.findByRole("link", {
      name: "octo-agent-alejandro[bot]",
    });
    expect(agentLink).toHaveAttribute(
      "href",
      "/agents/octo-agent-alejandro%5Bbot%5D",
    );

    fireEvent.click(agentLink);
    expect(
      screen.getByRole("heading", { name: "octo-agent-alejandro[bot]" }),
    ).toBeInTheDocument();
    expect(screen.getByRole("link", { name: "Agents" })).toHaveAttribute(
      "aria-current",
      "page",
    );
  });

  it("renders issue detail with validated external GitHub link", async () => {
    stubTelemetryFetch(makeFreshHealth());

    render(
      <MemoryRouter initialEntries={["/issues/42?repo=timfpark/fabrica"]}>
        <App />
      </MemoryRouter>,
    );

    expect(
      screen.getByRole("heading", { name: "Issue #42" }),
    ).toBeInTheDocument();
    expect(screen.getByRole("link", { name: "Issues" })).toHaveAttribute(
      "aria-current",
      "page",
    );
    const githubLink = screen.getByRole("link", {
      name: "timfpark/fabrica#42",
    });
    expect(githubLink).toHaveAttribute(
      "href",
      "https://github.com/timfpark/fabrica/issues/42",
    );
    expect(githubLink).toHaveAttribute("target", "_blank");
    expect(githubLink).toHaveAttribute("rel", "noopener noreferrer");

    await waitFor(() => {
      expect(screen.getByText("sqlite")).toBeInTheDocument();
    });
  });

  it("shows the conditional staleness banner when reconciliation lags or agents are stale/offline", async () => {
    const staleSyncIso = new Date(Date.now() - 20 * 60_000).toISOString();
    stubTelemetryFetch(
      makeFreshHealth({
        repo_sync: [{ repo: "timfpark/fabrica", last_synced_at: staleSyncIso }],
      }),
      makeFleetAgents([
        makeAgentEntry({ status: "stale" }),
        makeAgentEntry({
          agent: "octo-agent-beatriz[bot]",
          status: "offline",
        }),
      ]),
    );

    render(
      <MemoryRouter initialEntries={["/"]}>
        <App />
      </MemoryRouter>,
    );

    const banner = await screen.findByRole("alert");
    expect(banner).toHaveTextContent(/GitHub reconciliation lagging/);
    expect(banner).toHaveTextContent(/timfpark\/fabrica/);
    expect(banner).toHaveTextContent(/1 stale agent/);
    expect(banner).toHaveTextContent(/1 offline agent/);
  });

  it("exposes the manual stream retry slot when degraded or polling", async () => {
    stubTelemetryFetch(makeFreshHealth());
    const onRetry = vi.fn<() => void>();

    render(
      <MemoryRouter initialEntries={["/kpis"]}>
        <App streamStatus="polling" onRetryStream={onRetry} />
      </MemoryRouter>,
    );

    expect(
      screen.getByRole("heading", { name: "Factory Metrics" }),
    ).toBeInTheDocument();
    expect(screen.getByText("Polling")).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "Retry" }));
    expect(onRetry).toHaveBeenCalledTimes(1);

    await waitFor(() => {
      expect(screen.getByText("sqlite")).toBeInTheDocument();
    });
  });

  it("redirects /backlog to /kpis with replace while preserving valid global query parameters", async () => {
    stubTelemetryFetch(makeFreshHealth());

    render(
      <MemoryRouter
        initialEntries={[
          "/",
          "/backlog?repo=timfpark%2Ffabrica&agent=octo-agent-alejandro%5Bbot%5D&window=7d&extra=drop",
        ]}
        initialIndex={1}
      >
        <App />
        <LocationProbe />
        <HistoryBackButton />
      </MemoryRouter>,
    );

    expect(
      screen.getByRole("heading", { name: "Factory Metrics" }),
    ).toBeInTheDocument();
    expect(
      screen.getByRole("link", { name: "Factory Metrics" }),
    ).toHaveAttribute("aria-current", "page");
    expect(screen.getByTestId("location-probe")).toHaveTextContent(
      "/kpis?repo=timfpark%2Ffabrica&agent=octo-agent-alejandro%5Bbot%5D&window=7d",
    );

    await waitFor(() => {
      expect(screen.getByText("sqlite")).toBeInTheDocument();
    });

    // Verify <Navigate replace /> replaced the /backlog entry so back navigation returns to "/".
    fireEvent.click(screen.getByRole("button", { name: "Go back" }));
    expect(screen.getByTestId("location-probe")).toHaveTextContent("/");
    expect(
      screen.getByRole("heading", { name: "Live Agent Fleet" }),
    ).toBeInTheDocument();
  });

  it("redirects /backlog preserving custom from/to bounds and stripping invalid query parameters", async () => {
    stubTelemetryFetch(makeFreshHealth());

    render(
      <MemoryRouter
        initialEntries={[
          "/backlog?repo=javascript:alert(1)&from=2026-12-10T00%3A00%3A00Z&to=2026-12-12T00%3A00%3A00Z&bogus=1",
        ]}
      >
        <App />
        <LocationProbe />
      </MemoryRouter>,
    );

    expect(
      screen.getByRole("heading", { name: "Factory Metrics" }),
    ).toBeInTheDocument();
    expect(screen.getByTestId("location-probe")).toHaveTextContent(
      "/kpis?from=2026-12-10T00%3A00%3A00Z&to=2026-12-12T00%3A00%3A00Z",
    );

    await waitFor(() => {
      expect(screen.getByText("sqlite")).toBeInTheDocument();
    });
  });

  it("redirects bare /backlog to /kpis without trailing query string", async () => {
    stubTelemetryFetch(makeFreshHealth());

    render(
      <MemoryRouter initialEntries={["/backlog"]}>
        <App />
        <LocationProbe />
      </MemoryRouter>,
    );

    expect(
      screen.getByRole("heading", { name: "Factory Metrics" }),
    ).toBeInTheDocument();
    expect(screen.getByTestId("location-probe")).toHaveTextContent("/kpis");

    await waitFor(() => {
      expect(screen.getByText("sqlite")).toBeInTheDocument();
    });
  });

  it("shows offline status and health alert when /v1/health fails", async () => {
    stubTelemetryFetch(new Error("network down"));

    render(
      <MemoryRouter initialEntries={["/kpis"]}>
        <App />
      </MemoryRouter>,
    );

    expect(
      screen.getByRole("heading", { name: "Factory Metrics" }),
    ).toBeInTheDocument();

    const alert = await screen.findByRole("alert");
    expect(alert).toHaveTextContent(/Unable to reach \/v1\/health/);
    expect(screen.getByText("Offline")).toBeInTheDocument();
  });

  it("wires live SSE status degradation, manual retry, and incremental fleet.updated frames into the shell header", async () => {
    StubEventSource.autoOpen = false;
    stubTelemetryFetch(makeFreshHealth());

    render(
      <MemoryRouter initialEntries={["/"]}>
        <App />
      </MemoryRouter>,
    );

    await waitFor(() => {
      expect(StubEventSource.instances).toHaveLength(1);
    });
    expect(screen.getByText("Reconnecting")).toBeInTheDocument();

    act(() => {
      StubEventSource.instances[0]!.emitOpen();
    });
    expect(screen.getByText("Live")).toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "Retry" }),
    ).not.toBeInTheDocument();

    // Incoming fleet.updated frame transitions agent to stale and surfaces the staleness banner.
    act(() => {
      StubEventSource.instances[0]!.emitNamedEvent(SSE_EVENT_FLEET_UPDATED, {
        agent: makeAgentEntry({ status: "stale" }),
      });
    });
    expect(await screen.findByText(/1 stale agent/)).toBeInTheDocument();

    // Three consecutive transient errors degrade the header badge to Polling and expose Retry.
    act(() => {
      StubEventSource.instances[0]!.emitError(EVENT_SOURCE_CONNECTING);
      StubEventSource.instances[0]!.emitError(EVENT_SOURCE_CONNECTING);
      StubEventSource.instances[0]!.emitError(EVENT_SOURCE_CONNECTING);
    });
    expect(screen.getByText("Polling")).toBeInTheDocument();
    expect(screen.getByTitle("Polling (SSE unavailable)")).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "Retry" }));
    await waitFor(() => {
      expect(StubEventSource.instances).toHaveLength(2);
    });

    act(() => {
      StubEventSource.instances[1]!.emitOpen();
    });
    expect(screen.getByText("Live")).toBeInTheDocument();
  });

  it("scopes the SSE URL to the route agent on /agents/:agent without query tokens", async () => {
    stubTelemetryFetch(makeFreshHealth());

    render(
      <MemoryRouter initialEntries={["/agents/octo-agent-alejandro%5Bbot%5D"]}>
        <App />
      </MemoryRouter>,
    );

    await waitFor(() => {
      expect(StubEventSource.instances).toHaveLength(1);
    });
    const sseUrl = StubEventSource.instances[0]!.url;
    expect(sseUrl).toContain("agent=octo-agent-alejandro%5Bbot%5D");
    expect(sseUrl).not.toMatch(/token|auth|secret|bearer/i);
  });
});
