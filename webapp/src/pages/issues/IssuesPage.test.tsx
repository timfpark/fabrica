import {
  act,
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "@testing-library/react";
import { MemoryRouter } from "react-router";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { components } from "../../api/client";
import {
  EVENT_SOURCE_CLOSED,
  EVENT_SOURCE_CONNECTING,
  EVENT_SOURCE_OPEN,
  SSE_EVENT_LIFECYCLE_UPDATED,
  SSE_EVENT_STREAM_HEARTBEAT,
} from "../../api/stream";
import { App } from "../../App";

type HealthResponse = components["schemas"]["HealthResponse"];
type FleetAgentsResponse = components["schemas"]["FleetAgentsResponse"];
type IssueLifecycleSummary = components["schemas"]["IssueLifecycleSummary"];
type IssuesListResponse = components["schemas"]["IssuesListResponse"];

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
    this.dispatch("open", new Event("open"));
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

function makeFreshHealth(): HealthResponse {
  const recentIso = new Date(Date.now() - 15_000).toISOString();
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

function makeFleetAgents(): FleetAgentsResponse {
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

function makeIssueSummary(
  overrides: Partial<IssueLifecycleSummary> = {},
): IssueLifecycleSummary {
  return {
    repo: "timfpark/fabrica",
    issue_number: 150,
    issue_trace_id: "trace-timfpark-fabrica-150",
    status: "in_progress",
    owner_agent: "octo-agent-alejandro[bot]",
    pr_number: 205,
    lead_time_ms: 3_600_000,
    cycle_time_ms: 1_800_000,
    pre_claim_triage_wait_ms: 600_000,
    pre_claim_backlog_wait_ms: 1_200_000,
    active_agent_execution_ms: 900_000,
    remote_ci_wait_ms: 300_000,
    peer_review_queue_wait_ms: 300_000,
    human_wait_ms: 300_000,
    unattributed_gap_ms: 0,
    rework_ms: 120_000,
    review_rounds: 2,
    rework_rounds: 1,
    escalation_count: 0,
    total_ai_credits: 2.75,
    total_input_tokens: 45_000,
    total_output_tokens: 12_000,
    updated_at: "2026-12-12T10:00:00Z",
    ...overrides,
  };
}

function stubIssuesFetch(handler: (url: URL) => Response | Promise<Response>) {
  const requestedUrls: URL[] = [];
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

      if (parsed.pathname === "/v1/health") {
        return Promise.resolve(
          new Response(JSON.stringify(makeFreshHealth()), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );
      }

      if (parsed.pathname === "/v1/fleet/agents") {
        return Promise.resolve(
          new Response(JSON.stringify(makeFleetAgents()), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );
      }

      if (parsed.pathname === "/v1/issues") {
        requestedUrls.push(parsed);
        return Promise.resolve(handler(parsed));
      }

      return Promise.resolve(new Response("{}", { status: 404 }));
    });

  return { spy, requestedUrls };
}

describe("IssuesPage (/issues)", () => {
  beforeEach(() => {
    StubEventSource.instances = [];
    vi.stubGlobal("EventSource", StubEventSource);
  });

  afterEach(() => {
    vi.useRealTimers();
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  it("renders repo column in All repositories mode, deep links, percent-encoded agent links, and cursor pagination", async () => {
    const page1: IssuesListResponse = {
      issues: [
        makeIssueSummary({
          repo: "timfpark/fabrica",
          issue_number: 150,
          issue_trace_id: "trace-150",
          owner_agent: "octo-agent-alejandro[bot]",
          pr_number: 205,
          status: "awaiting_review",
        }),
      ],
      next_cursor: "cursor-page-2",
    };
    const page2: IssuesListResponse = {
      issues: [
        makeIssueSummary({
          repo: "octo/demo",
          issue_number: 77,
          issue_trace_id: "trace-77",
          owner_agent: "octo-agent-beatriz[bot]",
          pr_number: null,
          status: "merged",
          escalation_count: 1,
        }),
      ],
      next_cursor: null,
    };

    const { requestedUrls } = stubIssuesFetch((url) => {
      const payload =
        url.searchParams.get("cursor") === "cursor-page-2" ? page2 : page1;
      return new Response(JSON.stringify(payload), {
        status: 200,
        headers: { "Content-Type": "application/json" },
      });
    });

    const { container } = render(
      <MemoryRouter initialEntries={["/issues"]}>
        <App />
      </MemoryRouter>,
    );

    const table = await screen.findByRole("table", {
      name: "Tracked issue lifecycles",
    });

    // All repositories mode shows the Repository column.
    expect(
      within(table).getByRole("columnheader", { name: "Repository" }),
    ).toBeInTheDocument();

    const issueLink = within(table).getByRole("link", { name: "#150" });
    expect(issueLink).toHaveAttribute(
      "href",
      "/issues/150?repo=timfpark%2Ffabrica",
    );

    const agentLink = within(table).getByRole("link", {
      name: "octo-agent-alejandro[bot]",
    });
    expect(agentLink).toHaveAttribute(
      "href",
      "/agents/octo-agent-alejandro%5Bbot%5D",
    );

    const prLink = within(table).getByRole("link", { name: "#205" });
    expect(prLink).toHaveAttribute(
      "href",
      "https://github.com/timfpark/fabrica/pull/205",
    );
    expect(prLink).toHaveAttribute("target", "_blank");
    expect(prLink).toHaveAttribute("rel", "noopener noreferrer");

    // Load page 2 via cursor pagination.
    fireEvent.click(screen.getByRole("button", { name: "Load more issues" }));

    await waitFor(() => {
      expect(
        within(table).getByRole("link", { name: "#77" }),
      ).toBeInTheDocument();
    });

    expect(
      requestedUrls.some(
        (url) => url.searchParams.get("cursor") === "cursor-page-2",
      ),
    ).toBe(true);
    expect(
      screen.queryByRole("button", { name: "Load more issues" }),
    ).not.toBeInTheDocument();

    // Zero inline style attributes (strict CSP style-src 'self').
    expect(container.querySelectorAll("[style]")).toHaveLength(0);
  });

  it("hides the repo column in single-repo mode and sends status, agent, and role query filters", async () => {
    const { requestedUrls } = stubIssuesFetch(() => {
      const payload: IssuesListResponse = {
        issues: [
          makeIssueSummary({
            repo: "timfpark/fabrica",
            issue_number: 150,
            status: "awaiting_human_merge",
          }),
        ],
        next_cursor: null,
      };
      return new Response(JSON.stringify(payload), {
        status: 200,
        headers: { "Content-Type": "application/json" },
      });
    });

    render(
      <MemoryRouter
        initialEntries={[
          "/issues?repo=timfpark%2Ffabrica&agent=octo-agent-alejandro%5Bbot%5D",
        ]}
      >
        <App />
      </MemoryRouter>,
    );

    const table = await screen.findByRole("table", {
      name: "Tracked issue lifecycles",
    });

    // Single-repo mode omits the Repository column.
    expect(
      within(table).queryByRole("columnheader", { name: "Repository" }),
    ).not.toBeInTheDocument();

    // Filter by lifecycle status and role.
    fireEvent.change(screen.getByLabelText("Lifecycle status"), {
      target: { value: "awaiting_human_merge" },
    });

    await waitFor(() => {
      expect(
        requestedUrls.some(
          (url) =>
            url.searchParams.get("repo") === "timfpark/fabrica" &&
            url.searchParams.get("agent") === "octo-agent-alejandro[bot]" &&
            url.searchParams.get("status") === "awaiting_human_merge",
        ),
      ).toBe(true);
    });

    fireEvent.change(screen.getByLabelText("Agent role"), {
      target: { value: "reviewer" },
    });

    await waitFor(() => {
      expect(
        requestedUrls.some(
          (url) =>
            url.searchParams.get("status") === "awaiting_human_merge" &&
            url.searchParams.get("role") === "reviewer" &&
            url.searchParams.get("agent") === "octo-agent-alejandro[bot]",
        ),
      ).toBe(true);
    });

    // Clearing local filters removes status and role from query params.
    fireEvent.click(screen.getByRole("button", { name: "Clear filters" }));

    await waitFor(() => {
      const last = requestedUrls[requestedUrls.length - 1];
      expect(last?.searchParams.get("status")).toBeNull();
      expect(last?.searchParams.get("role")).toBeNull();
    });
  });

  it("applies live lifecycle.updated SSE events and renders untrusted payload strings safely as text", async () => {
    const xssActor = '<img src=x onerror="alert(1)">[bot]';
    stubIssuesFetch(() => {
      const payload: IssuesListResponse = {
        issues: [
          makeIssueSummary({
            repo: "timfpark/fabrica",
            issue_number: 150,
            status: "in_progress",
            owner_agent: xssActor,
          }),
        ],
        next_cursor: null,
      };
      return new Response(JSON.stringify(payload), {
        status: 200,
        headers: { "Content-Type": "application/json" },
      });
    });

    const { container } = render(
      <MemoryRouter initialEntries={["/issues"]}>
        <App />
      </MemoryRouter>,
    );

    const table = await screen.findByRole("table", {
      name: "Tracked issue lifecycles",
    });

    // XSS payload is rendered strictly as text, never injected as an <img> tag.
    expect(within(table).getByText(xssActor)).toBeInTheDocument();
    expect(container.querySelectorAll("img")).toHaveLength(0);
    expect(container.querySelectorAll("script")).toHaveLength(0);

    // Incoming lifecycle.updated frame updates row status in place.
    await waitFor(() => {
      expect(StubEventSource.instances).toHaveLength(1);
    });

    act(() => {
      StubEventSource.instances[0]!.emitNamedEvent(
        SSE_EVENT_LIFECYCLE_UPDATED,
        {
          lifecycle: makeIssueSummary({
            repo: "timfpark/fabrica",
            issue_number: 150,
            status: "merged",
            owner_agent: xssActor,
          }),
        },
      );
    });

    expect(await within(table).findByText("Merged")).toBeInTheDocument();
  });

  it("recomputes rolling preset timeBounds on visibility_resume refresh while pinning snapshot bounds for Load more", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-12-13T10:00:00.000Z"));

    let visibilityState: DocumentVisibilityState = "visible";
    const originalVisibility = Object.getOwnPropertyDescriptor(
      document,
      "visibilityState",
    );
    Object.defineProperty(document, "visibilityState", {
      configurable: true,
      get: () => visibilityState,
    });

    const calls: Array<{
      readonly from: string | null;
      readonly to: string | null;
      readonly cursor: string | null;
    }> = [];
    let snapshotIndex = 0;

    stubIssuesFetch((url) => {
      const cursor = url.searchParams.get("cursor");
      calls.push({
        from: url.searchParams.get("from"),
        to: url.searchParams.get("to"),
        cursor,
      });

      if (cursor === null) {
        snapshotIndex += 1;
        const payload: IssuesListResponse = {
          issues: [
            makeIssueSummary({
              issue_number: 200 + snapshotIndex,
              issue_trace_id: `trace-snap-${snapshotIndex}`,
            }),
          ],
          next_cursor: `issues-cursor-${snapshotIndex}`,
        };
        return new Response(JSON.stringify(payload), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }

      const page: IssuesListResponse = {
        issues: [
          makeIssueSummary({
            issue_number: 100 + calls.length,
            issue_trace_id: `trace-page-${calls.length}`,
          }),
        ],
        next_cursor: null,
      };
      return new Response(JSON.stringify(page), {
        status: 200,
        headers: { "Content-Type": "application/json" },
      });
    });

    try {
      render(
        <MemoryRouter initialEntries={["/issues?window=30d"]}>
          <App />
        </MemoryRouter>,
      );

      await act(async () => {
        await vi.advanceTimersByTimeAsync(0);
      });
      expect(calls).toHaveLength(1);
      expect(calls[0]).toEqual({
        from: "2026-11-13T10:00:00.000Z",
        to: "2026-12-13T10:00:00.000Z",
        cursor: null,
      });

      // Advance clock 25s (SSE live, no refresh) -> Load more stays pinned to initial bounds.
      await act(async () => {
        await vi.advanceTimersByTimeAsync(25_000);
      });
      await act(async () => {
        fireEvent.click(
          screen.getByRole("button", { name: "Load more issues" }),
        );
        await vi.advanceTimersByTimeAsync(0);
      });
      expect(calls).toHaveLength(2);
      expect(calls[1]).toEqual({
        from: "2026-11-13T10:00:00.000Z",
        to: "2026-12-13T10:00:00.000Z",
        cursor: "issues-cursor-1",
      });

      // Hide tab for 65s (keeping SSE alive with heartbeats) then resume -> visibility_resume recomputes rolling 30d bounds.
      await act(async () => {
        visibilityState = "hidden";
        document.dispatchEvent(new Event("visibilitychange"));
        await vi.advanceTimersByTimeAsync(15_000);
        StubEventSource.instances[0]!.emitNamedEvent(
          SSE_EVENT_STREAM_HEARTBEAT,
          { ts: new Date().toISOString(), latest_seq: 1 },
        );
        await vi.advanceTimersByTimeAsync(30_000);
        StubEventSource.instances[0]!.emitNamedEvent(
          SSE_EVENT_STREAM_HEARTBEAT,
          { ts: new Date().toISOString(), latest_seq: 1 },
        );
        await vi.advanceTimersByTimeAsync(20_000);
        visibilityState = "visible";
        document.dispatchEvent(new Event("visibilitychange"));
        await vi.advanceTimersByTimeAsync(0);
      });
      expect(calls).toHaveLength(3);
      expect(calls[2]).toEqual({
        from: "2026-11-13T10:01:30.000Z",
        to: "2026-12-13T10:01:30.000Z",
        cursor: null,
      });

      // Advance clock 10s -> Load more pins to the refreshed snapshot's bounds.
      await act(async () => {
        await vi.advanceTimersByTimeAsync(10_000);
      });
      await act(async () => {
        fireEvent.click(
          screen.getByRole("button", { name: "Load more issues" }),
        );
        await vi.advanceTimersByTimeAsync(0);
      });
      expect(calls).toHaveLength(4);
      expect(calls[3]).toEqual({
        from: "2026-11-13T10:01:30.000Z",
        to: "2026-12-13T10:01:30.000Z",
        cursor: "issues-cursor-2",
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

  it("keeps explicit custom timeBounds fixed across poll refresh and Load more", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-12-13T10:00:00.000Z"));
    vi.stubGlobal("EventSource", undefined);

    const calls: Array<{
      readonly from: string | null;
      readonly to: string | null;
      readonly cursor: string | null;
    }> = [];

    stubIssuesFetch((url) => {
      const cursor = url.searchParams.get("cursor");
      calls.push({
        from: url.searchParams.get("from"),
        to: url.searchParams.get("to"),
        cursor,
      });
      const payload: IssuesListResponse = {
        issues: [
          makeIssueSummary({
            issue_number: cursor === null ? 301 : 300,
            issue_trace_id: cursor === null ? "trace-301" : "trace-300",
          }),
        ],
        next_cursor: cursor === null ? "custom-cursor-1" : null,
      };
      return new Response(JSON.stringify(payload), {
        status: 200,
        headers: { "Content-Type": "application/json" },
      });
    });

    render(
      <MemoryRouter
        initialEntries={[
          "/issues?from=2026-12-10T00:00:00Z&to=2026-12-12T00:00:00Z",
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
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Load more issues" }));
      await vi.advanceTimersByTimeAsync(0);
    });

    expect(calls).toEqual([
      {
        from: "2026-12-10T00:00:00Z",
        to: "2026-12-12T00:00:00Z",
        cursor: null,
      },
      {
        from: "2026-12-10T00:00:00Z",
        to: "2026-12-12T00:00:00Z",
        cursor: null,
      },
      {
        from: "2026-12-10T00:00:00Z",
        to: "2026-12-12T00:00:00Z",
        cursor: "custom-cursor-1",
      },
    ]);
  });
});
