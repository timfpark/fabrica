import {
  act,
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "@testing-library/react";
import { MemoryRouter, useLocation } from "react-router";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { components } from "../../api/client";
import {
  EVENT_SOURCE_CLOSED,
  EVENT_SOURCE_CONNECTING,
  EVENT_SOURCE_OPEN,
} from "../../api/stream";
import { App } from "../../App";

type HealthResponse = components["schemas"]["HealthResponse"];
type FleetAgentsResponse = components["schemas"]["FleetAgentsResponse"];
type AgentsSummaryResponse = components["schemas"]["AgentsSummaryResponse"];
type AgentRosterSummary = components["schemas"]["AgentRosterSummary"];

class StubEventSource {
  static instances: StubEventSource[] = [];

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
    queueMicrotask(() => {
      if (!this.closed) {
        this.emitOpen();
      }
    });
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
    const set = this.listeners.get("open");
    if (set === undefined) {
      return;
    }
    const event = new Event("open");
    for (const listener of set) {
      if (typeof listener === "function") {
        listener(event);
      } else {
        listener.handleEvent(event);
      }
    }
  }
}

function makeFreshHealth(): HealthResponse {
  const recentIso = new Date(Date.now() - 20_000).toISOString();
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

function makeRosterEntry(
  overrides: Partial<AgentRosterSummary> = {},
): AgentRosterSummary {
  return {
    agent: "octo-agent-alejandro[bot]",
    overall_status: "active",
    repos: ["timfpark/fabrica", "octo/demo"],
    active_issue_count: 2,
    authored_issues: 5,
    merged_prs: 4,
    reviews_submitted: 7,
    escalations: 1,
    total_ai_credits: 12.5,
    last_seen_at: new Date(Date.now() - 10_000).toISOString(),
    ...overrides,
  };
}

function LocationProbe() {
  const location = useLocation();
  return (
    <output data-testid="location-probe">
      {`${location.pathname}${location.search}`}
    </output>
  );
}

describe("AgentsPage (/agents)", () => {
  beforeEach(() => {
    StubEventSource.instances = [];
    vi.stubGlobal("EventSource", StubEventSource);
  });

  afterEach(() => {
    vi.useRealTimers();
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  it("renders grouped cross-repo roster with rolled-up status order, metrics, and percent-encoded [bot] links", async () => {
    const requestedUrls: string[] = [];
    const rosterPayload: AgentsSummaryResponse = {
      agents: [
        makeRosterEntry({
          agent: "octo-agent-carmen[bot]",
          overall_status: "offline",
          repos: ["octo/demo"],
          active_issue_count: 0,
          authored_issues: 1,
          merged_prs: 1,
          reviews_submitted: 2,
          escalations: 0,
          total_ai_credits: 2.25,
        }),
        makeRosterEntry({
          agent: "octo-agent-beatriz[bot]",
          overall_status: "stale",
          repos: ["timfpark/fabrica"],
          active_issue_count: 1,
          authored_issues: 3,
          merged_prs: 2,
          reviews_submitted: 5,
          escalations: 2,
          total_ai_credits: 8.75,
        }),
        makeRosterEntry({
          agent: "octo-agent-alejandro[bot]",
          overall_status: "active",
          repos: ["timfpark/fabrica", "octo/demo"],
          active_issue_count: 2,
          authored_issues: 6,
          merged_prs: 5,
          reviews_submitted: 9,
          escalations: 0,
          total_ai_credits: 14.5,
        }),
      ],
    };

    const emptyFleet: FleetAgentsResponse = { agents: [] };

    vi.spyOn(globalThis, "fetch").mockImplementation((input) => {
      const url =
        typeof input === "string"
          ? input
          : input instanceof URL
            ? input.toString()
            : input.url;
      requestedUrls.push(url);

      if (url.includes("/v1/health")) {
        return Promise.resolve(
          new Response(JSON.stringify(makeFreshHealth()), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );
      }
      if (url.includes("/v1/fleet/agents")) {
        return Promise.resolve(
          new Response(JSON.stringify(emptyFleet), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );
      }
      if (url.includes("/v1/agents")) {
        return Promise.resolve(
          new Response(JSON.stringify(rosterPayload), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );
      }
      return Promise.resolve(new Response("{}", { status: 404 }));
    });

    const { container } = render(
      <MemoryRouter initialEntries={["/agents?window=7d"]}>
        <App />
        <LocationProbe />
      </MemoryRouter>,
    );

    const alejandroLink = await screen.findByRole("link", {
      name: "octo-agent-alejandro[bot]",
    });
    expect(alejandroLink).toHaveAttribute(
      "href",
      "/agents/octo-agent-alejandro%5Bbot%5D?window=7d",
    );

    expect(screen.getByTestId("agents-summary-active")).toHaveTextContent("1");
    expect(screen.getByTestId("agents-summary-stale")).toHaveTextContent("1");
    expect(screen.getByTestId("agents-summary-offline")).toHaveTextContent("1");

    const table = screen.getByRole("table");
    const rows = within(table).getAllByRole("row");
    // Header + 3 data rows sorted by active > stale > idle > unmonitored > offline
    expect(rows).toHaveLength(4);
    expect(rows[1]).toHaveTextContent("octo-agent-alejandro[bot]");
    expect(rows[1]).toHaveTextContent("14.50");
    expect(rows[2]).toHaveTextContent("octo-agent-beatriz[bot]");
    expect(rows[2]).toHaveTextContent("8.75");
    expect(rows[3]).toHaveTextContent("octo-agent-carmen[bot]");
    expect(rows[3]).toHaveTextContent("2.25");

    const agentsCall = requestedUrls.find(
      (u) => u.includes("/v1/agents") && !u.includes("/activity"),
    );
    expect(agentsCall).toBeDefined();
    const parsed = new URL(agentsCall!);
    expect(parsed.searchParams.get("from")).toBeTruthy();
    expect(parsed.searchParams.get("to")).toBeTruthy();
    expect(parsed.searchParams.get("repo")).toBeNull();

    // Clicking a repo badge narrows the URL scope to that repository.
    const demoButtons = within(rows[1]!).getAllByRole("button", {
      name: "octo/demo",
    });
    fireEvent.click(demoButtons[0]!);
    expect(screen.getByTestId("location-probe")).toHaveTextContent(
      "/agents?window=7d&repo=octo%2Fdemo",
    );

    // Zero inline styles (CSP style-src 'self').
    expect(container.querySelectorAll("[style]")).toHaveLength(0);
  });

  it("forwards ?repo= filter to GET /v1/agents and retries cleanly after HTTP failure", async () => {
    let attempts = 0;
    const requestedUrls: string[] = [];

    vi.spyOn(globalThis, "fetch").mockImplementation((input) => {
      const url =
        typeof input === "string"
          ? input
          : input instanceof URL
            ? input.toString()
            : input.url;
      requestedUrls.push(url);

      if (url.includes("/v1/health")) {
        return Promise.resolve(
          new Response(JSON.stringify(makeFreshHealth()), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );
      }
      if (url.includes("/v1/fleet/agents")) {
        return Promise.resolve(
          new Response(JSON.stringify({ agents: [] }), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );
      }
      if (url.includes("/v1/agents")) {
        attempts += 1;
        if (attempts === 1) {
          return Promise.resolve(
            new Response(
              JSON.stringify({ error: "internal", message: "db busy" }),
              { status: 500, headers: { "Content-Type": "application/json" } },
            ),
          );
        }
        return Promise.resolve(
          new Response(
            JSON.stringify({
              agents: [
                makeRosterEntry({
                  agent: "octo-agent-diego[bot]",
                  repos: ["octo/demo"],
                }),
              ],
            } satisfies AgentsSummaryResponse),
            { status: 200, headers: { "Content-Type": "application/json" } },
          ),
        );
      }
      return Promise.resolve(new Response("{}", { status: 404 }));
    });

    render(
      <MemoryRouter initialEntries={["/agents?repo=octo/demo"]}>
        <App />
      </MemoryRouter>,
    );

    expect(
      await screen.findByText(/Unable to load agent roster \(HTTP 500\)/),
    ).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "Retry" }));

    expect(
      await screen.findByRole("link", { name: "octo-agent-diego[bot]" }),
    ).toBeInTheDocument();

    await waitFor(() => {
      const scopedCall = requestedUrls.find(
        (u) => u.includes("/v1/agents") && u.includes("repo=octo%2Fdemo"),
      );
      expect(scopedCall).toBeDefined();
    });
  });

  it("recomputes rolling preset timeBounds on poll and visibility_resume refreshes", async () => {
    vi.useFakeTimers();
    const t0 = new Date("2026-12-13T10:00:00.000Z");
    vi.setSystemTime(t0);
    vi.stubGlobal("EventSource", undefined);

    let visibilityState: DocumentVisibilityState = "visible";
    const originalVisibility = Object.getOwnPropertyDescriptor(
      document,
      "visibilityState",
    );
    Object.defineProperty(document, "visibilityState", {
      configurable: true,
      get: () => visibilityState,
    });

    const agentsBounds: Array<{ from: string | null; to: string | null }> = [];
    vi.spyOn(globalThis, "fetch").mockImplementation((input) => {
      const url =
        typeof input === "string"
          ? input
          : input instanceof URL
            ? input.toString()
            : input.url;

      if (url.includes("/v1/health")) {
        return Promise.resolve(
          new Response(JSON.stringify(makeFreshHealth()), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );
      }
      if (url.includes("/v1/fleet/agents")) {
        return Promise.resolve(
          new Response(JSON.stringify({ agents: [] }), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );
      }
      if (url.includes("/v1/agents")) {
        const parsed = new URL(url);
        agentsBounds.push({
          from: parsed.searchParams.get("from"),
          to: parsed.searchParams.get("to"),
        });
        return Promise.resolve(
          new Response(
            JSON.stringify({
              agents: [makeRosterEntry()],
            } satisfies AgentsSummaryResponse),
            { status: 200, headers: { "Content-Type": "application/json" } },
          ),
        );
      }
      return Promise.resolve(new Response("{}", { status: 404 }));
    });

    try {
      render(
        <MemoryRouter initialEntries={["/agents?window=24h"]}>
          <App />
        </MemoryRouter>,
      );

      await act(async () => {
        await vi.advanceTimersByTimeAsync(0);
      });
      expect(agentsBounds).toHaveLength(1);
      expect(agentsBounds[0]).toEqual({
        from: "2026-12-12T10:00:00.000Z",
        to: "2026-12-13T10:00:00.000Z",
      });

      // Slow poll interval on /agents is 60s -> advances rolling bounds by 60s.
      await act(async () => {
        await vi.advanceTimersByTimeAsync(60_000);
      });
      expect(agentsBounds).toHaveLength(2);
      expect(agentsBounds[1]).toEqual({
        from: "2026-12-12T10:01:00.000Z",
        to: "2026-12-13T10:01:00.000Z",
      });

      // Hide tab > 60s then resume -> visibility_resume advances rolling bounds.
      await act(async () => {
        visibilityState = "hidden";
        document.dispatchEvent(new Event("visibilitychange"));
        await vi.advanceTimersByTimeAsync(65_000);
        visibilityState = "visible";
        document.dispatchEvent(new Event("visibilitychange"));
        await vi.advanceTimersByTimeAsync(0);
      });
      expect(agentsBounds).toHaveLength(3);
      expect(agentsBounds[2]).toEqual({
        from: "2026-12-12T10:02:05.000Z",
        to: "2026-12-13T10:02:05.000Z",
      });
    } finally {
      if (originalVisibility !== undefined) {
        Object.defineProperty(document, "visibilityState", originalVisibility);
      } else {
        delete (document as { visibilityState?: DocumentVisibilityState })
          .visibilityState;
      }
    }
  });

  it("keeps explicit custom timeBounds fixed across poll refreshes", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-12-13T10:00:00.000Z"));
    vi.stubGlobal("EventSource", undefined);

    const agentsBounds: Array<{ from: string | null; to: string | null }> = [];
    vi.spyOn(globalThis, "fetch").mockImplementation((input) => {
      const url =
        typeof input === "string"
          ? input
          : input instanceof URL
            ? input.toString()
            : input.url;

      if (url.includes("/v1/health")) {
        return Promise.resolve(
          new Response(JSON.stringify(makeFreshHealth()), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );
      }
      if (url.includes("/v1/fleet/agents")) {
        return Promise.resolve(
          new Response(JSON.stringify({ agents: [] }), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );
      }
      if (url.includes("/v1/agents")) {
        const parsed = new URL(url);
        agentsBounds.push({
          from: parsed.searchParams.get("from"),
          to: parsed.searchParams.get("to"),
        });
        return Promise.resolve(
          new Response(
            JSON.stringify({
              agents: [makeRosterEntry()],
            } satisfies AgentsSummaryResponse),
            { status: 200, headers: { "Content-Type": "application/json" } },
          ),
        );
      }
      return Promise.resolve(new Response("{}", { status: 404 }));
    });

    render(
      <MemoryRouter
        initialEntries={[
          "/agents?from=2026-12-10T00:00:00Z&to=2026-12-12T00:00:00Z",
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

    expect(agentsBounds).toHaveLength(2);
    expect(agentsBounds[0]).toEqual({
      from: "2026-12-10T00:00:00Z",
      to: "2026-12-12T00:00:00Z",
    });
    expect(agentsBounds[1]).toEqual(agentsBounds[0]);
  });

  it("clears previous-scope rows and counts while loading a new repo scope and renders scoped error on failure", async () => {
    let resolveDemoAttempt1: ((response: Response) => void) | null = null;
    let resolveDemoAttempt2: ((response: Response) => void) | null = null;
    let demoAttempts = 0;

    const allRepoRoster: AgentsSummaryResponse = {
      agents: [
        makeRosterEntry({
          agent: "octo-agent-alejandro[bot]",
          overall_status: "active",
          repos: ["timfpark/fabrica", "octo/demo"],
        }),
        makeRosterEntry({
          agent: "octo-agent-beatriz[bot]",
          overall_status: "stale",
          repos: ["timfpark/fabrica"],
        }),
      ],
    };

    const demoRoster: AgentsSummaryResponse = {
      agents: [
        makeRosterEntry({
          agent: "octo-agent-diego[bot]",
          overall_status: "idle",
          repos: ["octo/demo"],
        }),
      ],
    };

    vi.spyOn(globalThis, "fetch").mockImplementation((input) => {
      const url =
        typeof input === "string"
          ? input
          : input instanceof URL
            ? input.toString()
            : input.url;

      if (url.includes("/v1/health")) {
        return Promise.resolve(
          new Response(JSON.stringify(makeFreshHealth()), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );
      }
      if (url.includes("/v1/fleet/agents")) {
        return Promise.resolve(
          new Response(JSON.stringify({ agents: [] }), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );
      }
      if (url.includes("/v1/agents")) {
        const parsed = new URL(url);
        const repo = parsed.searchParams.get("repo");
        if (repo === "octo/demo") {
          demoAttempts += 1;
          if (demoAttempts === 1) {
            return new Promise<Response>((resolve) => {
              resolveDemoAttempt1 = resolve;
            });
          }
          return new Promise<Response>((resolve) => {
            resolveDemoAttempt2 = resolve;
          });
        }
        return Promise.resolve(
          new Response(JSON.stringify(allRepoRoster), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );
      }
      return Promise.resolve(new Response("{}", { status: 404 }));
    });

    render(
      <MemoryRouter initialEntries={["/agents?window=7d"]}>
        <App />
      </MemoryRouter>,
    );

    expect(
      await screen.findByRole("link", { name: "octo-agent-alejandro[bot]" }),
    ).toBeInTheDocument();
    expect(screen.getByTestId("agents-summary-active")).toHaveTextContent("1");
    expect(screen.getByTestId("agents-summary-stale")).toHaveTextContent("1");

    // Click the octo/demo RepoBadge to switch filters.repo while /v1/agents stays pending.
    const table = screen.getByRole("table");
    fireEvent.click(within(table).getByRole("button", { name: "octo/demo" }));

    expect(await screen.findByText("Loading agent roster")).toBeInTheDocument();
    expect(
      screen.queryByRole("link", { name: "octo-agent-alejandro[bot]" }),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole("link", { name: "octo-agent-beatriz[bot]" }),
    ).not.toBeInTheDocument();
    expect(screen.getByTestId("agents-summary-active")).toHaveTextContent("0");
    expect(screen.getByTestId("agents-summary-stale")).toHaveTextContent("0");

    // Fail the new repo scope's /v1/agents request -> scoped error state, no stale rows or refresh banner.
    expect(resolveDemoAttempt1).not.toBeNull();
    await act(async () => {
      resolveDemoAttempt1!(
        new Response(JSON.stringify({ error: "internal" }), {
          status: 500,
          headers: { "Content-Type": "application/json" },
        }),
      );
      await Promise.resolve();
    });

    expect(
      await screen.findByText("Unable to load agent roster"),
    ).toBeInTheDocument();
    expect(
      screen.getByText(/Unable to load agent roster \(HTTP 500\)/),
    ).toBeInTheDocument();
    expect(screen.queryByText("Roster refresh failed")).not.toBeInTheDocument();
    expect(
      screen.queryByRole("link", { name: "octo-agent-alejandro[bot]" }),
    ).not.toBeInTheDocument();
    expect(screen.getByTestId("agents-summary-active")).toHaveTextContent("0");

    // Retrying a failed initial scope load returns immediately to the loading notice.
    fireEvent.click(screen.getByRole("button", { name: "Retry" }));
    expect(screen.getByText("Loading agent roster")).toBeInTheDocument();

    expect(resolveDemoAttempt2).not.toBeNull();
    await act(async () => {
      resolveDemoAttempt2!(
        new Response(JSON.stringify(demoRoster), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        }),
      );
      await Promise.resolve();
    });

    expect(
      await screen.findByRole("link", { name: "octo-agent-diego[bot]" }),
    ).toBeInTheDocument();
    expect(screen.getByTestId("agents-summary-idle")).toHaveTextContent("1");
    expect(screen.getByTestId("agents-summary-active")).toHaveTextContent("0");
  });

  it("clears previous-scope rows and counts on time-window change and renders scoped error if new window fails", async () => {
    let resolve24hFetch: ((response: Response) => void) | null = null;
    let agentsCalls = 0;

    const sevenDayRoster: AgentsSummaryResponse = {
      agents: [
        makeRosterEntry({
          agent: "octo-agent-alejandro[bot]",
          overall_status: "active",
        }),
      ],
    };

    vi.spyOn(globalThis, "fetch").mockImplementation((input) => {
      const url =
        typeof input === "string"
          ? input
          : input instanceof URL
            ? input.toString()
            : input.url;

      if (url.includes("/v1/health")) {
        return Promise.resolve(
          new Response(JSON.stringify(makeFreshHealth()), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );
      }
      if (url.includes("/v1/fleet/agents")) {
        return Promise.resolve(
          new Response(JSON.stringify({ agents: [] }), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );
      }
      if (url.includes("/v1/agents")) {
        agentsCalls += 1;
        if (agentsCalls === 1) {
          return Promise.resolve(
            new Response(JSON.stringify(sevenDayRoster), {
              status: 200,
              headers: { "Content-Type": "application/json" },
            }),
          );
        }
        return new Promise<Response>((resolve) => {
          resolve24hFetch = resolve;
        });
      }
      return Promise.resolve(new Response("{}", { status: 404 }));
    });

    render(
      <MemoryRouter initialEntries={["/agents?window=7d"]}>
        <App />
      </MemoryRouter>,
    );

    expect(
      await screen.findByRole("link", { name: "octo-agent-alejandro[bot]" }),
    ).toBeInTheDocument();
    expect(screen.getByTestId("agents-summary-active")).toHaveTextContent("1");

    // Switch time window preset from 7d -> 24h in FilterToolbar.
    fireEvent.click(screen.getByRole("button", { name: "24h" }));

    expect(await screen.findByText("Loading agent roster")).toBeInTheDocument();
    expect(
      screen.queryByRole("link", { name: "octo-agent-alejandro[bot]" }),
    ).not.toBeInTheDocument();
    expect(screen.getByTestId("agents-summary-active")).toHaveTextContent("0");

    // Fail the 24h fetch -> scoped error notice, not stale 7d rows.
    expect(resolve24hFetch).not.toBeNull();
    await act(async () => {
      resolve24hFetch!(
        new Response(JSON.stringify({ error: "unavailable" }), {
          status: 503,
          headers: { "Content-Type": "application/json" },
        }),
      );
      await Promise.resolve();
    });

    expect(
      await screen.findByText("Unable to load agent roster"),
    ).toBeInTheDocument();
    expect(
      screen.getByText(/Unable to load agent roster \(HTTP 503\)/),
    ).toBeInTheDocument();
    expect(screen.queryByText("Roster refresh failed")).not.toBeInTheDocument();
    expect(
      screen.queryByRole("link", { name: "octo-agent-alejandro[bot]" }),
    ).not.toBeInTheDocument();
    expect(screen.getByTestId("agents-summary-active")).toHaveTextContent("0");
  });

  it("retains the roster on network failure but clears rows and counts on same-scope poll HTTP 404", async () => {
    vi.useFakeTimers();
    vi.stubGlobal("EventSource", undefined);
    const agent = makeRosterEntry();
    const roster = vi
      .fn<() => Promise<Response>>()
      .mockResolvedValueOnce(Response.json({ agents: [agent] }))
      .mockRejectedValueOnce(new TypeError("offline"))
      .mockResolvedValueOnce(Response.json({}, { status: 404 }));
    vi.spyOn(globalThis, "fetch").mockImplementation((input) => {
      const { pathname } = new URL(
        input instanceof Request ? input.url : input,
      );
      if (pathname === "/v1/health") {
        return Promise.resolve(Response.json(makeFreshHealth()));
      }
      if (pathname === "/v1/fleet/agents") {
        return Promise.resolve(Response.json({ agents: [] }));
      }
      if (pathname === "/v1/agents") {
        return roster();
      }
      throw new Error(`Unexpected request: ${pathname}`);
    });

    render(
      <MemoryRouter initialEntries={["/agents"]}>
        <App />
      </MemoryRouter>,
    );
    await act(async () => {
      await vi.advanceTimersByTimeAsync(60_000);
    });
    expect(screen.getByText("Roster refresh failed")).toBeInTheDocument();
    expect(screen.getByRole("link", { name: agent.agent })).toBeInTheDocument();
    expect(screen.getByTestId("agents-summary-active")).toHaveTextContent("1");

    await act(async () => {
      await vi.advanceTimersByTimeAsync(60_000);
    });
    expect(screen.getByRole("alert")).toHaveTextContent("HTTP 404");
    expect(screen.queryByText("Roster refresh failed")).not.toBeInTheDocument();
    expect(
      screen.queryByRole("link", { name: agent.agent }),
    ).not.toBeInTheDocument();
    expect(screen.getByTestId("agents-summary-active")).toHaveTextContent("0");
  });

  it("preserves current rows with refresh error banner on same-scope background refresh failure and keeps rows visible during retry", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-12-13T10:00:00.000Z"));
    vi.stubGlobal("EventSource", undefined);

    let resolveRetryFetch: ((response: Response) => void) | null = null;
    let agentsCalls = 0;

    const initialRoster: AgentsSummaryResponse = {
      agents: [
        makeRosterEntry({
          agent: "octo-agent-alejandro[bot]",
          overall_status: "active",
          merged_prs: 4,
        }),
      ],
    };

    const refreshedRoster: AgentsSummaryResponse = {
      agents: [
        makeRosterEntry({
          agent: "octo-agent-alejandro[bot]",
          overall_status: "active",
          merged_prs: 6,
        }),
      ],
    };

    vi.spyOn(globalThis, "fetch").mockImplementation((input) => {
      const url =
        typeof input === "string"
          ? input
          : input instanceof URL
            ? input.toString()
            : input.url;

      if (url.includes("/v1/health")) {
        return Promise.resolve(
          new Response(JSON.stringify(makeFreshHealth()), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );
      }
      if (url.includes("/v1/fleet/agents")) {
        return Promise.resolve(
          new Response(JSON.stringify({ agents: [] }), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );
      }
      if (url.includes("/v1/agents")) {
        agentsCalls += 1;
        if (agentsCalls === 1) {
          return Promise.resolve(
            new Response(JSON.stringify(initialRoster), {
              status: 200,
              headers: { "Content-Type": "application/json" },
            }),
          );
        }
        if (agentsCalls === 2) {
          return Promise.resolve(
            new Response(JSON.stringify({ error: "transient" }), {
              status: 503,
              headers: { "Content-Type": "application/json" },
            }),
          );
        }
        return new Promise<Response>((resolve) => {
          resolveRetryFetch = resolve;
        });
      }
      return Promise.resolve(new Response("{}", { status: 404 }));
    });

    render(
      <MemoryRouter initialEntries={["/agents?window=24h"]}>
        <App />
      </MemoryRouter>,
    );

    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(
      screen.getByRole("link", { name: "octo-agent-alejandro[bot]" }),
    ).toBeInTheDocument();
    expect(screen.getByTestId("agents-summary-active")).toHaveTextContent("1");

    // Advance 60s to trigger same-scope background poll refresh, which fails with HTTP 503.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(60_000);
    });

    expect(screen.getByText("Roster refresh failed")).toBeInTheDocument();
    expect(
      screen.getByText(/Unable to load agent roster \(HTTP 503\)/),
    ).toBeInTheDocument();
    expect(
      screen.getByRole("link", { name: "octo-agent-alejandro[bot]" }),
    ).toBeInTheDocument();
    expect(screen.getByTestId("agents-summary-active")).toHaveTextContent("1");

    // Retrying a failed same-scope refresh keeps current rows visible while pending.
    const refreshAlert = screen.getByRole("alert");
    fireEvent.click(
      within(refreshAlert).getByRole("button", { name: "Retry" }),
    );
    expect(screen.queryByText("Loading agent roster")).not.toBeInTheDocument();
    expect(screen.queryByText("Roster refresh failed")).not.toBeInTheDocument();
    expect(
      screen.getByRole("link", { name: "octo-agent-alejandro[bot]" }),
    ).toBeInTheDocument();

    expect(resolveRetryFetch).not.toBeNull();
    await act(async () => {
      resolveRetryFetch!(
        new Response(JSON.stringify(refreshedRoster), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        }),
      );
      await Promise.resolve();
    });

    expect(screen.getByRole("table")).toHaveTextContent("6");
    expect(screen.queryByText("Roster refresh failed")).not.toBeInTheDocument();
  });
});
