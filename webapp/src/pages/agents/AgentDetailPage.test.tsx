import { StrictMode } from "react";
import {
  act,
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "@testing-library/react";
import { Link, MemoryRouter } from "react-router";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { components } from "../../api/client";
import {
  EVENT_SOURCE_CLOSED,
  EVENT_SOURCE_CONNECTING,
  EVENT_SOURCE_OPEN,
  SSE_EVENT_FLEET_UPDATED,
  SSE_EVENT_TELEMETRY_EVENT,
} from "../../api/stream";
import { App } from "../../App";

type HealthResponse = components["schemas"]["HealthResponse"];
type FleetAgentView = components["schemas"]["FleetAgentView"];
type AgentActivityResponse = components["schemas"]["AgentActivityResponse"];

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

function makeFleetState(
  overrides: Partial<FleetAgentView> = {},
): FleetAgentView {
  return {
    repo: "timfpark/fabrica",
    agent: "octo-agent-alejandro[bot]",
    run_id: "run-fabrica-1",
    runner_version: "0.1.0",
    status: "active",
    stage: "implementation",
    stage_started_at: new Date(Date.now() - 95_000).toISOString(),
    issue_number: 148,
    pr_number: 221,
    model: "gpt-5.3-codex",
    active_issue_count: 1,
    last_seen_at: new Date(Date.now() - 5_000).toISOString(),
    host_profile: {
      os: "linux",
      arch: "x86_64",
      cpu_count: 8,
      containerized: true,
    },
    ...overrides,
  };
}

function makeStoredEvent(
  seq: number,
  overrides: {
    readonly event_id?: string;
    readonly ts?: string;
    readonly level?: components["schemas"]["LogLevel"];
    readonly event?: string;
    readonly repo?: string;
    readonly agent?: string;
    readonly stage?: string | null;
    readonly issue_number?: number | null;
    readonly pr_number?: number | null;
  } = {},
) {
  return {
    seq,
    record: {
      telemetry_schema_version: 1,
      event_id: overrides.event_id ?? `evt-${seq}`,
      ts: overrides.ts ?? "2026-12-13T08:00:00Z",
      level: overrides.level ?? ("info" as const),
      event: overrides.event ?? "stage.started",
      repo: overrides.repo ?? "timfpark/fabrica",
      agent: overrides.agent ?? "octo-agent-alejandro[bot]",
      run_id: "run-fabrica-1",
      stage: overrides.stage ?? "implementation",
      issue_number: overrides.issue_number ?? 148,
      pr_number: overrides.pr_number ?? 221,
    },
  };
}

type TestActivityPayload = Omit<AgentActivityResponse, "recent_events"> & {
  recent_events: Array<ReturnType<typeof makeStoredEvent>>;
};

function makeActivityResponse(
  overrides: Partial<TestActivityPayload> = {},
): TestActivityPayload {
  return {
    agent: "octo-agent-alejandro[bot]",
    overall_status: "active",
    fleet_states: [
      makeFleetState(),
      makeFleetState({
        repo: "octo/demo",
        run_id: "run-demo-2",
        status: "idle",
        stage: "idle",
        stage_started_at: null,
        issue_number: null,
        pr_number: null,
        model: null,
        active_issue_count: 0,
      }),
    ],
    totals: {
      authored_issues: 5,
      merged_prs: 4,
      reviews_submitted: 9,
      escalations: 1,
      active_execution_ms: 3_660_000,
      total_ai_credits: 18.25,
      total_input_tokens: 1_250_000,
      total_output_tokens: 45_200,
    },
    repos: [
      {
        repo: "timfpark/fabrica",
        authored_issues: 3,
        merged_prs: 3,
        reviews_submitted: 5,
        escalations: 1,
        active_execution_ms: 2_400_000,
        total_ai_credits: 12.0,
        total_input_tokens: 900_000,
        total_output_tokens: 30_000,
        last_seen_at: new Date(Date.now() - 5_000).toISOString(),
      },
      {
        repo: "octo/demo",
        authored_issues: 2,
        merged_prs: 1,
        reviews_submitted: 4,
        escalations: 0,
        active_execution_ms: 1_260_000,
        total_ai_credits: 6.25,
        total_input_tokens: 350_000,
        total_output_tokens: 15_200,
        last_seen_at: new Date(Date.now() - 60_000).toISOString(),
      },
    ],
    recent_issues: [
      {
        repo: "timfpark/fabrica",
        issue_number: 148,
        issue_trace_id: "trace-148",
        pr_number: 221,
        roles: ["author"],
        status: "in_progress",
        updated_at: "2026-12-13T08:10:00Z",
      },
      {
        repo: "octo/demo",
        issue_number: 77,
        issue_trace_id: "trace-77",
        pr_number: 89,
        roles: ["reviewer"],
        status: "awaiting_review",
        updated_at: "2026-12-13T07:50:00Z",
      },
      {
        repo: "timfpark/fabrica",
        issue_number: 120,
        issue_trace_id: "trace-120",
        pr_number: 199,
        roles: ["author", "reviewer"],
        status: "merged",
        updated_at: "2026-12-12T22:00:00Z",
      },
    ],
    recent_events: [
      makeStoredEvent(102, {
        event: "stage.completed",
        ts: "2026-12-13T08:05:00Z",
      }),
      makeStoredEvent(101, {
        event: "stage.started",
        ts: "2026-12-13T08:00:00Z",
      }),
    ],
    next_cursor: "cursor-page-2",
    ...overrides,
  };
}

describe("AgentDetailPage (/agents/{agent})", () => {
  beforeEach(() => {
    StubEventSource.instances = [];
    vi.stubGlobal("EventSource", StubEventSource);
  });

  afterEach(() => {
    vi.useRealTimers();
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  it("round-trips percent-encoded [bot] routes, renders live strips, metrics, work history roles, and validated links", async () => {
    const requestedUrls: string[] = [];
    const activity = makeActivityResponse();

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
          new Response(JSON.stringify({ agents: activity.fleet_states }), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );
      }
      if (url.includes("/v1/agents/octo-agent-alejandro%5Bbot%5D/activity")) {
        return Promise.resolve(
          new Response(JSON.stringify(activity), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );
      }
      return Promise.resolve(new Response("{}", { status: 404 }));
    });

    const { container } = render(
      <MemoryRouter initialEntries={["/agents/octo-agent-alejandro%5Bbot%5D"]}>
        <App />
      </MemoryRouter>,
    );

    expect(
      await screen.findByRole("heading", {
        name: "octo-agent-alejandro[bot]",
      }),
    ).toBeInTheDocument();

    // Live status strips for both repositories
    const fabricaStrip = await screen.findByRole("article", {
      name: "Live status for octo-agent-alejandro[bot] on timfpark/fabrica",
    });
    expect(fabricaStrip).toHaveTextContent("Stage 3 · Implementation");
    expect(fabricaStrip).toHaveTextContent("gpt-5.3-codex");
    expect(
      within(fabricaStrip).getByTestId("elapsed-stage-timer"),
    ).toHaveTextContent(/1m 3\ds/);
    expect(
      within(fabricaStrip).getByRole("link", { name: "#148" }),
    ).toHaveAttribute("href", "/issues/148?repo=timfpark%2Ffabrica");
    const prLink = within(fabricaStrip).getByRole("link", { name: "PR #221" });
    expect(prLink).toHaveAttribute(
      "href",
      "https://github.com/timfpark/fabrica/pull/221",
    );
    expect(prLink).toHaveAttribute("target", "_blank");
    expect(prLink).toHaveAttribute("rel", "noopener noreferrer");

    const demoStrip = screen.getByRole("article", {
      name: "Live status for octo-agent-alejandro[bot] on octo/demo",
    });
    expect(demoStrip).toHaveTextContent("Idle");

    // Aggregate metrics
    const metricsRegion = screen.getByRole("region", {
      name: "Aggregate agent metrics",
    });
    expect(metricsRegion).toHaveTextContent("18.25");
    expect(metricsRegion).toHaveTextContent("1.3M in / 45.2k out");
    expect(metricsRegion).toHaveTextContent("1h 01m");

    // Unified cross-repo work history with author / reviewer / both badges
    const workHistoryTable = screen.getByRole("table", {
      name: "Unified cross-repository work history",
    });
    const historyRows = within(workHistoryTable).getAllByRole("row");
    expect(historyRows).toHaveLength(4);
    expect(historyRows[1]).toHaveTextContent("author");
    expect(historyRows[1]).toHaveTextContent("In Progress");
    expect(historyRows[2]).toHaveTextContent("reviewer");
    expect(historyRows[2]).toHaveTextContent("Awaiting Review");
    expect(historyRows[3]).toHaveTextContent("both");
    expect(historyRows[3]).toHaveTextContent("Merged");

    // Validated external GitHub issue link in work history
    const externalIssueLink = within(historyRows[1]!).getByRole("link", {
      name: "GitHub",
    });
    expect(externalIssueLink).toHaveAttribute(
      "href",
      "https://github.com/timfpark/fabrica/issues/148",
    );
    expect(externalIssueLink).toHaveAttribute("rel", "noopener noreferrer");

    // API request encoded [bot] and SSE subscribed to agent scope
    const activityUrl = requestedUrls.find((u) => u.includes("/activity"));
    expect(activityUrl).toContain(
      "/v1/agents/octo-agent-alejandro%5Bbot%5D/activity",
    );
    await waitFor(() => {
      expect(StubEventSource.instances).toHaveLength(1);
    });
    expect(StubEventSource.instances[0]!.url).toContain(
      "agent=octo-agent-alejandro%5Bbot%5D",
    );

    // Zero inline styles (CSP style-src 'self')
    expect(container.querySelectorAll("[style]")).toHaveLength(0);
  });

  it("applies live agent-filtered SSE frames and loads older events via cursor pagination", async () => {
    const requestedCursors: Array<string | null> = [];
    const page1 = makeActivityResponse({
      recent_events: [
        makeStoredEvent(102, { event: "stage.completed" }),
        makeStoredEvent(101, { event: "stage.started" }),
      ],
      next_cursor: "cursor-older-1",
    });
    const page2 = makeActivityResponse({
      recent_events: [
        makeStoredEvent(101, { event: "stage.started" }),
        makeStoredEvent(100, { event: "issue.claimed" }),
      ],
      next_cursor: null,
    });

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
          new Response(JSON.stringify({ agents: page1.fleet_states }), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );
      }
      if (url.includes("/v1/agents/") && url.includes("/activity")) {
        const parsed = new URL(url);
        const cursor = parsed.searchParams.get("cursor");
        requestedCursors.push(cursor);
        const payload = cursor === "cursor-older-1" ? page2 : page1;
        return Promise.resolve(
          new Response(JSON.stringify(payload), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );
      }
      return Promise.resolve(new Response("{}", { status: 404 }));
    });

    render(
      <MemoryRouter initialEntries={["/agents/octo-agent-alejandro%5Bbot%5D"]}>
        <App />
      </MemoryRouter>,
    );

    expect(await screen.findByText("stage.completed")).toBeInTheDocument();
    expect(screen.getByTestId("agent-event-count")).toHaveTextContent(
      "2 events",
    );

    await waitFor(() => {
      expect(StubEventSource.instances).toHaveLength(1);
    });

    // Live fleet.updated transitions the octo/demo instance to active/review
    act(() => {
      StubEventSource.instances[0]!.emitNamedEvent(SSE_EVENT_FLEET_UPDATED, {
        agent: makeFleetState({
          repo: "octo/demo",
          run_id: "run-demo-2",
          status: "active",
          stage: "review",
          issue_number: 77,
          pr_number: 89,
          model: "claude-sonnet-4.6",
        }),
      });
    });

    const demoStrip = screen.getByRole("article", {
      name: "Live status for octo-agent-alejandro[bot] on octo/demo",
    });
    expect(demoStrip).toHaveTextContent("Stage 4 · Review");
    expect(demoStrip).toHaveTextContent("claude-sonnet-4.6");

    // Live telemetry.event for this agent is prepended; another agent's event is ignored.
    act(() => {
      StubEventSource.instances[0]!.emitNamedEvent(
        SSE_EVENT_TELEMETRY_EVENT,
        makeStoredEvent(103, {
          event: "review.submitted",
          repo: "octo/demo",
          stage: "review",
          level: "info",
        }),
      );
      StubEventSource.instances[0]!.emitNamedEvent(
        SSE_EVENT_TELEMETRY_EVENT,
        makeStoredEvent(104, {
          agent: "octo-agent-beatriz[bot]",
          event: "other.agent.event",
        }),
      );
    });

    expect(screen.getByText("review.submitted")).toBeInTheDocument();
    expect(screen.queryByText("other.agent.event")).not.toBeInTheDocument();
    expect(screen.getByTestId("agent-event-count")).toHaveTextContent(
      "3 events",
    );

    // Cursor pagination loads older events and deduplicates overlapping seq 101.
    fireEvent.click(screen.getByRole("button", { name: "Load older events" }));

    expect(await screen.findByText("issue.claimed")).toBeInTheDocument();
    expect(screen.getByTestId("agent-event-count")).toHaveTextContent(
      "4 events",
    );
    expect(
      screen.queryByRole("button", { name: "Load older events" }),
    ).not.toBeInTheDocument();
    expect(requestedCursors).toContain("cursor-older-1");
  });

  it("renders untrusted error strings as plain text without HTML injection", async () => {
    const xssPayload = "<img src=x onerror=alert(1)>";
    const activity = makeActivityResponse({
      fleet_states: [
        makeFleetState({
          last_error: xssPayload,
        }),
      ],
    });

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
          new Response(JSON.stringify({ agents: activity.fleet_states }), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );
      }
      if (url.includes("/v1/agents/") && url.includes("/activity")) {
        return Promise.resolve(
          new Response(JSON.stringify(activity), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );
      }
      return Promise.resolve(new Response("{}", { status: 404 }));
    });

    const { container } = render(
      <MemoryRouter initialEntries={["/agents/octo-agent-alejandro%5Bbot%5D"]}>
        <App />
      </MemoryRouter>,
    );

    expect(await screen.findByText(xssPayload)).toBeInTheDocument();
    expect(container.querySelector("img")).toBeNull();
  });

  it("re-enables cursor pagination when a snapshot reload supersedes an in-flight load-more request", async () => {
    let resolveStaleLoadMore: ((response: Response) => void) | null = null;

    const initialAllRepoPage = makeActivityResponse({
      recent_events: [
        makeStoredEvent(202, {
          event: "all.repo.initial",
          repo: "timfpark/fabrica",
        }),
      ],
      next_cursor: "cursor-all-repo-2",
    });

    const staleAllRepoPage2 = makeActivityResponse({
      recent_events: [
        makeStoredEvent(201, {
          event: "stale.page.event",
          repo: "octo/demo",
        }),
      ],
      next_cursor: null,
    });

    const fabricaSnapshot = makeActivityResponse({
      fleet_states: [makeFleetState({ repo: "timfpark/fabrica" })],
      recent_events: [
        makeStoredEvent(302, {
          event: "fabrica.snapshot.event",
          repo: "timfpark/fabrica",
        }),
      ],
      next_cursor: "cursor-fabrica-2",
    });

    const fabricaPage2 = makeActivityResponse({
      fleet_states: [makeFleetState({ repo: "timfpark/fabrica" })],
      recent_events: [
        makeStoredEvent(301, {
          event: "fabrica.older.event",
          repo: "timfpark/fabrica",
        }),
      ],
      next_cursor: null,
    });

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
          new Response(
            JSON.stringify({ agents: initialAllRepoPage.fleet_states }),
            {
              status: 200,
              headers: { "Content-Type": "application/json" },
            },
          ),
        );
      }
      if (url.includes("/v1/agents/") && url.includes("/activity")) {
        const parsed = new URL(url);
        const repo = parsed.searchParams.get("repo");
        const cursor = parsed.searchParams.get("cursor");

        if (repo === null && cursor === "cursor-all-repo-2") {
          return new Promise<Response>((resolve) => {
            resolveStaleLoadMore = resolve;
          });
        }
        if (repo === "timfpark/fabrica" && cursor === null) {
          return Promise.resolve(
            new Response(JSON.stringify(fabricaSnapshot), {
              status: 200,
              headers: { "Content-Type": "application/json" },
            }),
          );
        }
        if (repo === "timfpark/fabrica" && cursor === "cursor-fabrica-2") {
          return Promise.resolve(
            new Response(JSON.stringify(fabricaPage2), {
              status: 200,
              headers: { "Content-Type": "application/json" },
            }),
          );
        }
        return Promise.resolve(
          new Response(JSON.stringify(initialAllRepoPage), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );
      }
      return Promise.resolve(new Response("{}", { status: 404 }));
    });

    render(
      <MemoryRouter initialEntries={["/agents/octo-agent-alejandro%5Bbot%5D"]}>
        <App />
      </MemoryRouter>,
    );

    expect(await screen.findByText("all.repo.initial")).toBeInTheDocument();

    // Start load-more; its fetch remains pending.
    fireEvent.click(screen.getByRole("button", { name: "Load older events" }));
    expect(
      screen.getByRole("button", { name: "Loading older events…" }),
    ).toBeDisabled();

    // Trigger a snapshot reload via RepoBadge while load-more is still in flight.
    const fabricaStrip = screen.getByRole("article", {
      name: "Live status for octo-agent-alejandro[bot] on timfpark/fabrica",
    });
    fireEvent.click(
      within(fabricaStrip).getByRole("button", {
        name: "timfpark/fabrica",
      }),
    );

    expect(
      await screen.findByText("fabrica.snapshot.event"),
    ).toBeInTheDocument();

    // The load-more button must be re-enabled by the fresh snapshot.
    const loadMoreButton = screen.getByRole("button", {
      name: "Load older events",
    });
    expect(loadMoreButton).toBeEnabled();

    // Resolving the stale load-more must not append stale events or break the button.
    expect(resolveStaleLoadMore).not.toBeNull();
    await act(async () => {
      resolveStaleLoadMore!(
        new Response(JSON.stringify(staleAllRepoPage2), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        }),
      );
      await Promise.resolve();
    });

    expect(screen.queryByText("stale.page.event")).not.toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: "Load older events" }),
    ).toBeEnabled();

    // Subsequent cursor pagination on the new snapshot works normally.
    fireEvent.click(screen.getByRole("button", { name: "Load older events" }));
    expect(await screen.findByText("fabrica.older.event")).toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "Load older events" }),
    ).not.toBeInTheDocument();
  });

  it("advances rolling bounds on poll refresh while pinning active snapshot bounds for Load older events", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-12-13T10:00:00.000Z"));
    vi.stubGlobal("EventSource", undefined);

    const calls: Array<{
      readonly from: string | null;
      readonly to: string | null;
      readonly cursor: string | null;
    }> = [];
    let snapshotCount = 0;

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
          new Response(JSON.stringify({ agents: [makeFleetState()] }), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );
      }
      if (url.includes("/v1/agents/") && url.includes("/activity")) {
        const parsed = new URL(url);
        const cursor = parsed.searchParams.get("cursor");
        calls.push({
          from: parsed.searchParams.get("from"),
          to: parsed.searchParams.get("to"),
          cursor,
        });

        if (cursor === null) {
          snapshotCount += 1;
          if (snapshotCount === 2) {
            // Simulate a failed poll refresh; pinned bounds from snapshot 1 must stay intact.
            return Promise.resolve(
              new Response(JSON.stringify({ error: "transient" }), {
                status: 503,
                headers: { "Content-Type": "application/json" },
              }),
            );
          }
          const payload = makeActivityResponse({
            recent_events: [
              makeStoredEvent(100 + snapshotCount, {
                event: `snapshot.${snapshotCount}`,
              }),
            ],
            next_cursor: `cursor-snap-${snapshotCount}`,
          });
          return Promise.resolve(
            new Response(JSON.stringify(payload), {
              status: 200,
              headers: { "Content-Type": "application/json" },
            }),
          );
        }

        const page = makeActivityResponse({
          recent_events: [
            makeStoredEvent(50 + calls.length, {
              event: `older.${cursor}`,
            }),
          ],
          next_cursor: null,
        });
        return Promise.resolve(
          new Response(JSON.stringify(page), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );
      }
      return Promise.resolve(new Response("{}", { status: 404 }));
    });

    render(
      <MemoryRouter initialEntries={["/agents/octo-agent-alejandro%5Bbot%5D"]}>
        <App />
      </MemoryRouter>,
    );

    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(calls).toHaveLength(1);
    expect(calls[0]).toEqual({
      from: "2026-12-12T10:00:00.000Z",
      to: "2026-12-13T10:00:00.000Z",
      cursor: null,
    });

    // Advance 15s -> fast poll fires and fails (503) using fresh 10:00:15Z bounds.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(15_000);
    });
    expect(calls).toHaveLength(2);
    expect(calls[1]).toEqual({
      from: "2026-12-12T10:00:15.000Z",
      to: "2026-12-13T10:00:15.000Z",
      cursor: null,
    });

    // Advance 5s and click Load older events -> must stay pinned to snapshot 1 (10:00:00Z).
    await act(async () => {
      await vi.advanceTimersByTimeAsync(5_000);
    });
    await act(async () => {
      fireEvent.click(
        screen.getByRole("button", { name: "Load older events" }),
      );
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(calls).toHaveLength(3);
    expect(calls[2]).toEqual({
      from: "2026-12-12T10:00:00.000Z",
      to: "2026-12-13T10:00:00.000Z",
      cursor: "cursor-snap-1",
    });

    // Advance remaining 10s -> next poll at 10:00:30Z succeeds and updates pinned bounds.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(10_000);
    });
    expect(calls).toHaveLength(4);
    expect(calls[3]).toEqual({
      from: "2026-12-12T10:00:30.000Z",
      to: "2026-12-13T10:00:30.000Z",
      cursor: null,
    });

    // Advance 4s and click Load older events -> pinned to snapshot 3 (10:00:30Z).
    await act(async () => {
      await vi.advanceTimersByTimeAsync(4_000);
    });
    await act(async () => {
      fireEvent.click(
        screen.getByRole("button", { name: "Load older events" }),
      );
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(calls).toHaveLength(5);
    expect(calls[4]).toEqual({
      from: "2026-12-12T10:00:30.000Z",
      to: "2026-12-13T10:00:30.000Z",
      cursor: "cursor-snap-3",
    });
  });

  it("keeps explicit custom timeBounds fixed across refresh and cursor pagination", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-12-13T10:00:00.000Z"));
    vi.stubGlobal("EventSource", undefined);

    const calls: Array<{
      readonly from: string | null;
      readonly to: string | null;
      readonly cursor: string | null;
    }> = [];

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
          new Response(JSON.stringify({ agents: [makeFleetState()] }), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );
      }
      if (url.includes("/v1/agents/") && url.includes("/activity")) {
        const parsed = new URL(url);
        const cursor = parsed.searchParams.get("cursor");
        calls.push({
          from: parsed.searchParams.get("from"),
          to: parsed.searchParams.get("to"),
          cursor,
        });
        const payload = makeActivityResponse({
          recent_events: [makeStoredEvent(cursor === null ? 201 : 200)],
          next_cursor: cursor === null ? "cursor-custom-1" : null,
        });
        return Promise.resolve(
          new Response(JSON.stringify(payload), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );
      }
      return Promise.resolve(new Response("{}", { status: 404 }));
    });

    render(
      <MemoryRouter
        initialEntries={[
          "/agents/octo-agent-alejandro%5Bbot%5D?from=2026-12-10T00:00:00Z&to=2026-12-12T00:00:00Z",
        ]}
      >
        <App />
      </MemoryRouter>,
    );

    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(15_000);
    });
    await act(async () => {
      fireEvent.click(
        screen.getByRole("button", { name: "Load older events" }),
      );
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
        cursor: "cursor-custom-1",
      },
    ]);
  });

  it("derives overallStatus purely from fleet.updated SSE frames under StrictMode", async () => {
    const consoleErrorSpy = vi
      .spyOn(console, "error")
      .mockImplementation(() => {});

    const activity = makeActivityResponse({
      overall_status: "active",
      fleet_states: [
        makeFleetState({ repo: "timfpark/fabrica", status: "active" }),
        makeFleetState({
          repo: "octo/demo",
          run_id: "run-demo-2",
          status: "idle",
          stage: "idle",
          stage_started_at: null,
          issue_number: null,
          pr_number: null,
          model: null,
          active_issue_count: 0,
        }),
      ],
    });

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
          new Response(JSON.stringify({ agents: activity.fleet_states }), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );
      }
      if (url.includes("/v1/agents/") && url.includes("/activity")) {
        return Promise.resolve(
          new Response(JSON.stringify(activity), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );
      }
      return Promise.resolve(new Response("{}", { status: 404 }));
    });

    render(
      <StrictMode>
        <MemoryRouter
          initialEntries={["/agents/octo-agent-alejandro%5Bbot%5D"]}
        >
          <App />
        </MemoryRouter>
      </StrictMode>,
    );

    const heading = await screen.findByRole("heading", {
      name: "octo-agent-alejandro[bot]",
    });
    const titleRow = heading.parentElement!;
    await waitFor(() => {
      expect(within(titleRow).getByText("Active")).toBeInTheDocument();
    });

    await waitFor(() => {
      expect(
        StubEventSource.instances.some((instance) => !instance.closed),
      ).toBe(true);
    });
    const activeStream = StubEventSource.instances.find(
      (instance) => !instance.closed,
    )!;

    // Transition timfpark/fabrica from active -> idle; rolled-up header status becomes Idle.
    act(() => {
      activeStream.emitNamedEvent(SSE_EVENT_FLEET_UPDATED, {
        agent: makeFleetState({
          repo: "timfpark/fabrica",
          status: "idle",
          stage: "idle",
          stage_started_at: null,
          issue_number: null,
          pr_number: null,
          model: null,
          active_issue_count: 0,
        }),
      });
    });

    expect(within(titleRow).getByText("Idle")).toBeInTheDocument();

    // Transition octo/demo from idle -> stale; rolled-up header status becomes Stale.
    act(() => {
      activeStream.emitNamedEvent(SSE_EVENT_FLEET_UPDATED, {
        agent: makeFleetState({
          repo: "octo/demo",
          run_id: "run-demo-2",
          status: "stale",
          stage: "review",
        }),
      });
    });

    expect(within(titleRow).getByText("Stale")).toBeInTheDocument();
    expect(consoleErrorSpy).not.toHaveBeenCalled();
  });

  it("resets previous agent data and displays loading state during agent-to-agent route transitions", async () => {
    let resolveBeatriz: ((response: Response) => void) | null = null;

    const alejandroActivity = makeActivityResponse({
      agent: "octo-agent-alejandro[bot]",
      overall_status: "active",
      totals: {
        authored_issues: 5,
        merged_prs: 4,
        reviews_submitted: 9,
        escalations: 1,
        active_execution_ms: 3_660_000,
        total_ai_credits: 18.25,
        total_input_tokens: 1_250_000,
        total_output_tokens: 45_200,
      },
      recent_events: [
        makeStoredEvent(401, {
          agent: "octo-agent-alejandro[bot]",
          event: "alejandro.only.event",
        }),
      ],
      next_cursor: "cursor-alejandro-2",
    });

    const beatrizActivity = makeActivityResponse({
      agent: "octo-agent-beatriz[bot]",
      overall_status: "idle",
      fleet_states: [
        makeFleetState({
          agent: "octo-agent-beatriz[bot]",
          run_id: "run-beatriz-1",
          status: "idle",
          stage: "idle",
          stage_started_at: null,
          issue_number: null,
          pr_number: null,
          model: null,
          active_issue_count: 0,
        }),
      ],
      totals: {
        authored_issues: 2,
        merged_prs: 2,
        reviews_submitted: 3,
        escalations: 0,
        active_execution_ms: 900_000,
        total_ai_credits: 4.5,
        total_input_tokens: 200_000,
        total_output_tokens: 12_000,
      },
      recent_events: [
        makeStoredEvent(501, {
          agent: "octo-agent-beatriz[bot]",
          event: "beatriz.only.event",
        }),
      ],
      next_cursor: null,
    });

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
          new Response(
            JSON.stringify({ agents: alejandroActivity.fleet_states }),
            {
              status: 200,
              headers: { "Content-Type": "application/json" },
            },
          ),
        );
      }
      if (url.includes("/v1/agents/octo-agent-alejandro%5Bbot%5D/activity")) {
        return Promise.resolve(
          new Response(JSON.stringify(alejandroActivity), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );
      }
      if (url.includes("/v1/agents/octo-agent-beatriz%5Bbot%5D/activity")) {
        return new Promise<Response>((resolve) => {
          resolveBeatriz = resolve;
        });
      }
      return Promise.resolve(new Response("{}", { status: 404 }));
    });

    render(
      <MemoryRouter initialEntries={["/agents/octo-agent-alejandro%5Bbot%5D"]}>
        <Link to="/agents/octo-agent-beatriz%5Bbot%5D">Switch to Beatriz</Link>
        <App />
      </MemoryRouter>,
    );

    expect(await screen.findByText("alejandro.only.event")).toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: "Load older events" }),
    ).toBeInTheDocument();

    // Navigate directly from Alejandro's detail page to Beatriz's detail page.
    fireEvent.click(screen.getByRole("link", { name: "Switch to Beatriz" }));

    // While Beatriz's snapshot is still pending, show loading state and hide Alejandro's data.
    const beatrizHeading = await screen.findByRole("heading", {
      name: "octo-agent-beatriz[bot]",
    });
    expect(screen.getByText("Loading agent activity")).toBeInTheDocument();
    expect(
      screen.getByText(
        "Fetching cross-repository activity for octo-agent-beatriz[bot].",
      ),
    ).toBeInTheDocument();
    expect(screen.queryByText("alejandro.only.event")).not.toBeInTheDocument();
    expect(screen.queryByText("18.25")).not.toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "Load older events" }),
    ).not.toBeInTheDocument();
    expect(
      within(beatrizHeading.parentElement!).queryByText("Active"),
    ).not.toBeInTheDocument();

    // Resolving Beatriz's snapshot renders Beatriz's data cleanly.
    expect(resolveBeatriz).not.toBeNull();
    await act(async () => {
      resolveBeatriz!(
        new Response(JSON.stringify(beatrizActivity), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        }),
      );
      await Promise.resolve();
    });

    expect(await screen.findByText("beatriz.only.event")).toBeInTheDocument();
    expect(screen.getByText("4.50")).toBeInTheDocument();
    expect(
      within(beatrizHeading.parentElement!).getByText("Idle"),
    ).toBeInTheDocument();
    expect(
      screen.queryByText("Loading agent activity"),
    ).not.toBeInTheDocument();
    expect(screen.queryByText("alejandro.only.event")).not.toBeInTheDocument();
  });

  it("clears nextCursor and loadMoreError while repo or time-window scope reloads are in flight", async () => {
    let resolveFabricaSnapshot: ((response: Response) => void) | null = null;
    let resolveSevenDaySnapshot: ((response: Response) => void) | null = null;

    const activityCalls: Array<{
      readonly repo: string | null;
      readonly cursor: string | null;
    }> = [];

    const allRepoSnapshot = makeActivityResponse({
      recent_events: [
        makeStoredEvent(601, {
          event: "all.repo.event",
          repo: "timfpark/fabrica",
        }),
      ],
      next_cursor: "cursor-all-repo-1",
    });

    const fabricaSnapshot = makeActivityResponse({
      fleet_states: [makeFleetState({ repo: "timfpark/fabrica" })],
      recent_events: [
        makeStoredEvent(701, {
          event: "fabrica.scoped.event",
          repo: "timfpark/fabrica",
        }),
      ],
      next_cursor: "cursor-fabrica-1",
    });

    const fabricaPage2 = makeActivityResponse({
      fleet_states: [makeFleetState({ repo: "timfpark/fabrica" })],
      recent_events: [
        makeStoredEvent(700, {
          event: "fabrica.older.event",
          repo: "timfpark/fabrica",
        }),
      ],
      next_cursor: "cursor-fabrica-2",
    });

    const sevenDaySnapshot = makeActivityResponse({
      fleet_states: [makeFleetState({ repo: "timfpark/fabrica" })],
      recent_events: [
        makeStoredEvent(801, {
          event: "seven.day.event",
          repo: "timfpark/fabrica",
        }),
      ],
      next_cursor: null,
    });

    let fabricaSnapshotRequests = 0;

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
          new Response(
            JSON.stringify({ agents: allRepoSnapshot.fleet_states }),
            {
              status: 200,
              headers: { "Content-Type": "application/json" },
            },
          ),
        );
      }
      if (url.includes("/v1/agents/") && url.includes("/activity")) {
        const parsed = new URL(url);
        const repo = parsed.searchParams.get("repo");
        const cursor = parsed.searchParams.get("cursor");
        activityCalls.push({ repo, cursor });

        if (repo === null && cursor === "cursor-all-repo-1") {
          return Promise.resolve(
            new Response(JSON.stringify({ error: "transient" }), {
              status: 503,
              headers: { "Content-Type": "application/json" },
            }),
          );
        }
        if (repo === "timfpark/fabrica" && cursor === null) {
          fabricaSnapshotRequests += 1;
          if (fabricaSnapshotRequests === 1) {
            return new Promise<Response>((resolve) => {
              resolveFabricaSnapshot = resolve;
            });
          }
          return new Promise<Response>((resolve) => {
            resolveSevenDaySnapshot = resolve;
          });
        }
        if (repo === "timfpark/fabrica" && cursor === "cursor-fabrica-1") {
          return Promise.resolve(
            new Response(JSON.stringify(fabricaPage2), {
              status: 200,
              headers: { "Content-Type": "application/json" },
            }),
          );
        }
        return Promise.resolve(
          new Response(JSON.stringify(allRepoSnapshot), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );
      }
      return Promise.resolve(new Response("{}", { status: 404 }));
    });

    render(
      <MemoryRouter initialEntries={["/agents/octo-agent-alejandro%5Bbot%5D"]}>
        <App />
      </MemoryRouter>,
    );

    expect(await screen.findByText("all.repo.event")).toBeInTheDocument();

    // Trigger a load-more failure so both nextCursor and loadMoreError are populated.
    fireEvent.click(screen.getByRole("button", { name: "Load older events" }));
    expect(await screen.findByRole("alert")).toHaveTextContent("HTTP 503");

    // Switch repo scope via RepoBadge while the new snapshot remains pending.
    const fabricaStrip = screen.getByRole("article", {
      name: "Live status for octo-agent-alejandro[bot] on timfpark/fabrica",
    });
    fireEvent.click(
      within(fabricaStrip).getByRole("button", { name: "timfpark/fabrica" }),
    );

    // While reloading for the new repo scope, old cursor, error, and events are cleared.
    expect(screen.getByText("Loading agent activity")).toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "Load older events" }),
    ).not.toBeInTheDocument();
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
    expect(screen.queryByText("all.repo.event")).not.toBeInTheDocument();

    // Resolve the repo-scoped snapshot and verify pagination uses the new scope's cursor.
    expect(resolveFabricaSnapshot).not.toBeNull();
    await act(async () => {
      resolveFabricaSnapshot!(
        new Response(JSON.stringify(fabricaSnapshot), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        }),
      );
      await Promise.resolve();
    });

    expect(await screen.findByText("fabrica.scoped.event")).toBeInTheDocument();

    // Pagination on the resolved repo scope uses cursor-fabrica-1 and advances to cursor-fabrica-2.
    fireEvent.click(screen.getByRole("button", { name: "Load older events" }));
    expect(await screen.findByText("fabrica.older.event")).toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: "Load older events" }),
    ).toBeEnabled();

    // Change the time window to 7d while its fetch stays pending -> cursor is cleared again.
    fireEvent.click(screen.getByRole("button", { name: "7d" }));
    expect(screen.getByText("Loading agent activity")).toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "Load older events" }),
    ).not.toBeInTheDocument();
    expect(screen.queryByText("fabrica.scoped.event")).not.toBeInTheDocument();

    expect(resolveSevenDaySnapshot).not.toBeNull();
    await act(async () => {
      resolveSevenDaySnapshot!(
        new Response(JSON.stringify(sevenDaySnapshot), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        }),
      );
      await Promise.resolve();
    });

    expect(await screen.findByText("seven.day.event")).toBeInTheDocument();
    expect(
      activityCalls.some(
        (call) =>
          call.repo === "timfpark/fabrica" &&
          call.cursor === "cursor-all-repo-1",
      ),
    ).toBe(false);
  });

  it.each(["poll", "pagination"])(
    "retains activity on network failure but clears status, events and cursor on same-scope %s HTTP 404",
    async (request) => {
      vi.useFakeTimers();
      vi.stubGlobal("EventSource", undefined);
      const activity = vi
        .fn<() => Promise<Response>>()
        .mockResolvedValueOnce(Response.json(makeActivityResponse()))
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
        if (pathname === "/v1/agents/octo-agent-alejandro%5Bbot%5D/activity") {
          return activity();
        }
        throw new Error(`Unexpected request: ${pathname}`);
      });

      render(
        <MemoryRouter
          initialEntries={["/agents/octo-agent-alejandro%5Bbot%5D"]}
        >
          <App />
        </MemoryRouter>,
      );
      await act(async () => {
        await vi.advanceTimersByTimeAsync(15_000);
      });
      expect(screen.getByText("Activity refresh failed")).toBeInTheDocument();
      expect(screen.getByText("2 instances")).toBeInTheDocument();
      expect(screen.getByText("stage.completed")).toBeInTheDocument();
      const more = screen.getByRole("button", { name: "Load older events" });
      expect(more).toBeEnabled();

      await act(async () => {
        if (request === "pagination") {
          fireEvent.click(more);
        } else {
          await vi.advanceTimersByTimeAsync(15_000);
        }
      });
      expect(screen.getByRole("alert")).toHaveTextContent("HTTP 404");
      expect(
        screen.queryByText("Activity refresh failed"),
      ).not.toBeInTheDocument();
      expect(screen.queryByText("Active")).not.toBeInTheDocument();
      expect(screen.queryByText("2 instances")).not.toBeInTheDocument();
      expect(screen.queryByText("stage.completed")).not.toBeInTheDocument();
      expect(
        screen.queryByRole("button", { name: "Load older events" }),
      ).not.toBeInTheDocument();
    },
  );

  it("discards stale Load older events response when an in-flight same-scope poll refresh commits first", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-12-13T10:00:00.000Z"));
    vi.stubGlobal("EventSource", undefined);

    const calls: Array<{
      readonly from: string | null;
      readonly to: string | null;
      readonly cursor: string | null;
    }> = [];
    let snapshotRequests = 0;
    let resolvePollRefresh: ((response: Response) => void) | null = null;
    let resolveStaleLoadMore: ((response: Response) => void) | null = null;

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
          new Response(JSON.stringify({ agents: [makeFleetState()] }), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );
      }
      if (url.includes("/v1/agents/") && url.includes("/activity")) {
        const parsed = new URL(url);
        const cursor = parsed.searchParams.get("cursor");
        calls.push({
          from: parsed.searchParams.get("from"),
          to: parsed.searchParams.get("to"),
          cursor,
        });

        if (cursor === null) {
          snapshotRequests += 1;
          if (snapshotRequests === 1) {
            return Promise.resolve(
              new Response(
                JSON.stringify(
                  makeActivityResponse({
                    recent_events: [
                      makeStoredEvent(101, { event: "snapshot1.event" }),
                    ],
                    next_cursor: "cursor-snap-1",
                  }),
                ),
                {
                  status: 200,
                  headers: { "Content-Type": "application/json" },
                },
              ),
            );
          }
          return new Promise<Response>((resolve) => {
            resolvePollRefresh = resolve;
          });
        }

        if (cursor === "cursor-snap-1") {
          return new Promise<Response>((resolve) => {
            resolveStaleLoadMore = resolve;
          });
        }

        return Promise.resolve(
          new Response(
            JSON.stringify(
              makeActivityResponse({
                recent_events: [
                  makeStoredEvent(200, { event: "snapshot2.page2" }),
                ],
                next_cursor: null,
              }),
            ),
            {
              status: 200,
              headers: { "Content-Type": "application/json" },
            },
          ),
        );
      }
      return Promise.resolve(new Response("{}", { status: 404 }));
    });

    render(
      <MemoryRouter initialEntries={["/agents/octo-agent-alejandro%5Bbot%5D"]}>
        <App />
      </MemoryRouter>,
    );

    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(screen.getByText("snapshot1.event")).toBeInTheDocument();

    // Trigger same-scope background poll; leave it in flight.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(15_000);
    });
    expect(resolvePollRefresh).not.toBeNull();
    expect(calls[1]).toEqual({
      from: "2026-12-12T10:00:15.000Z",
      to: "2026-12-13T10:00:15.000Z",
      cursor: null,
    });

    // Click Load older events while poll is still in flight -> uses snapshot 1 bounds and cursor.
    fireEvent.click(screen.getByRole("button", { name: "Load older events" }));
    expect(resolveStaleLoadMore).not.toBeNull();
    expect(
      screen.getByRole("button", { name: "Loading older events…" }),
    ).toBeDisabled();
    expect(calls[2]).toEqual({
      from: "2026-12-12T10:00:00.000Z",
      to: "2026-12-13T10:00:00.000Z",
      cursor: "cursor-snap-1",
    });

    // Background poll commits first with snapshot 2 bounds and cursor.
    await act(async () => {
      resolvePollRefresh!(
        new Response(
          JSON.stringify(
            makeActivityResponse({
              recent_events: [
                makeStoredEvent(201, { event: "snapshot2.event" }),
              ],
              next_cursor: "cursor-snap-2",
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

    expect(screen.getByText("snapshot2.event")).toBeInTheDocument();
    expect(screen.queryByText("snapshot1.event")).not.toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: "Load older events" }),
    ).toBeEnabled();

    // Stale Load older events resolves next -> must be discarded without corrupting events or nextCursor.
    await act(async () => {
      resolveStaleLoadMore!(
        new Response(
          JSON.stringify(
            makeActivityResponse({
              recent_events: [
                makeStoredEvent(100, { event: "stale.snap1.page2" }),
              ],
              next_cursor: "cursor-snap-1-next",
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

    expect(screen.queryByText("stale.snap1.page2")).not.toBeInTheDocument();
    expect(screen.getByText("snapshot2.event")).toBeInTheDocument();
    expect(screen.getByTestId("agent-event-count")).toHaveTextContent(
      "1 event",
    );

    // Next pagination click must pair snapshot 2 bounds with cursor-snap-2 (not cursor-snap-1-next).
    await act(async () => {
      fireEvent.click(
        screen.getByRole("button", { name: "Load older events" }),
      );
      await vi.advanceTimersByTimeAsync(0);
    });

    expect(calls[3]).toEqual({
      from: "2026-12-12T10:00:15.000Z",
      to: "2026-12-13T10:00:15.000Z",
      cursor: "cursor-snap-2",
    });
    expect(screen.getByText("snapshot2.page2")).toBeInTheDocument();
    expect(screen.getByTestId("agent-event-count")).toHaveTextContent(
      "2 events",
    );
    expect(
      screen.queryByRole("button", { name: "Load older events" }),
    ).not.toBeInTheDocument();
  });

  it("completes Load older events against surviving snapshot when an in-flight same-scope poll refresh fails first", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-12-13T10:00:00.000Z"));
    vi.stubGlobal("EventSource", undefined);

    const calls: Array<{
      readonly from: string | null;
      readonly to: string | null;
      readonly cursor: string | null;
    }> = [];
    let snapshotRequests = 0;
    let resolvePollRefresh: ((response: Response) => void) | null = null;
    let resolveLoadMore: ((response: Response) => void) | null = null;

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
          new Response(JSON.stringify({ agents: [makeFleetState()] }), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );
      }
      if (url.includes("/v1/agents/") && url.includes("/activity")) {
        const parsed = new URL(url);
        const cursor = parsed.searchParams.get("cursor");
        calls.push({
          from: parsed.searchParams.get("from"),
          to: parsed.searchParams.get("to"),
          cursor,
        });

        if (cursor === null) {
          snapshotRequests += 1;
          if (snapshotRequests === 1) {
            return Promise.resolve(
              new Response(
                JSON.stringify(
                  makeActivityResponse({
                    recent_events: [
                      makeStoredEvent(101, { event: "snapshot1.event" }),
                    ],
                    next_cursor: "cursor-snap-1",
                  }),
                ),
                {
                  status: 200,
                  headers: { "Content-Type": "application/json" },
                },
              ),
            );
          }
          return new Promise<Response>((resolve) => {
            resolvePollRefresh = resolve;
          });
        }

        if (cursor === "cursor-snap-1") {
          return new Promise<Response>((resolve) => {
            resolveLoadMore = resolve;
          });
        }

        return Promise.resolve(
          new Response(
            JSON.stringify(
              makeActivityResponse({
                recent_events: [
                  makeStoredEvent(99, { event: "snapshot1.page3" }),
                ],
                next_cursor: null,
              }),
            ),
            {
              status: 200,
              headers: { "Content-Type": "application/json" },
            },
          ),
        );
      }
      return Promise.resolve(new Response("{}", { status: 404 }));
    });

    render(
      <MemoryRouter initialEntries={["/agents/octo-agent-alejandro%5Bbot%5D"]}>
        <App />
      </MemoryRouter>,
    );

    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(screen.getByText("snapshot1.event")).toBeInTheDocument();

    // Start background poll and leave it in flight.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(15_000);
    });
    expect(resolvePollRefresh).not.toBeNull();

    // Start Load older events against snapshot 1 while poll is in flight.
    fireEvent.click(screen.getByRole("button", { name: "Load older events" }));
    expect(resolveLoadMore).not.toBeNull();

    // Background poll fails first -> applied snapshot generation must NOT advance.
    await act(async () => {
      resolvePollRefresh!(
        new Response(JSON.stringify({ error: "transient" }), {
          status: 503,
          headers: { "Content-Type": "application/json" },
        }),
      );
      await Promise.resolve();
    });

    expect(screen.getByText("Activity refresh failed")).toBeInTheDocument();
    expect(screen.getByText("snapshot1.event")).toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: "Loading older events…" }),
    ).toBeDisabled();

    // Load older events resolves -> appends page 2 onto surviving snapshot 1.
    await act(async () => {
      resolveLoadMore!(
        new Response(
          JSON.stringify(
            makeActivityResponse({
              recent_events: [
                makeStoredEvent(100, { event: "snapshot1.page2" }),
              ],
              next_cursor: "cursor-snap-1-next",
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

    expect(screen.getByText("snapshot1.page2")).toBeInTheDocument();
    expect(screen.getByTestId("agent-event-count")).toHaveTextContent(
      "2 events",
    );
    expect(
      screen.getByRole("button", { name: "Load older events" }),
    ).toBeEnabled();

    // Next pagination click stays pinned to snapshot 1 bounds with cursor-snap-1-next.
    await act(async () => {
      fireEvent.click(
        screen.getByRole("button", { name: "Load older events" }),
      );
      await vi.advanceTimersByTimeAsync(0);
    });

    expect(calls[3]).toEqual({
      from: "2026-12-12T10:00:00.000Z",
      to: "2026-12-13T10:00:00.000Z",
      cursor: "cursor-snap-1-next",
    });
    expect(screen.getByText("snapshot1.page3")).toBeInTheDocument();
  });
});
