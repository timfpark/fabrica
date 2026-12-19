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
  SSE_EVENT_FLEET_UPDATED,
  SSE_EVENT_STREAM_RESYNC_REQUIRED,
  SSE_EVENT_TELEMETRY_EVENT,
} from "../../api/stream";
import { App } from "../../App";
import { FleetAgentCard } from "./FleetAgentCard";
import { FleetEscalation } from "./FleetEscalation";
import { MAX_LIVE_TAIL_EVENTS } from "./fleetHelpers";

type HealthResponse = components["schemas"]["HealthResponse"];
type FleetAgentsResponse = components["schemas"]["FleetAgentsResponse"];
type FleetAgentView = components["schemas"]["FleetAgentView"];
type Escalation = components["schemas"]["FleetEscalationSummary"];
type HandoffPage = components["schemas"]["FleetEscalationPage"];

function makeEscalation(overrides: Partial<Escalation> = {}): Escalation {
  return {
    event_id: "handoff-42",
    state: "outstanding",
    occurred_at: new Date(Date.now() - 12 * 60_000).toISOString(),
    issue_number: 42,
    stage: "readiness",
    reason_code: "needs_clarification",
    ...overrides,
  };
}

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

  emitReconnect(): void {
    this.readyState = EVENT_SOURCE_CONNECTING;
    this.dispatch("error", new Event("error"));
    this.emitOpen();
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
  const recentIso = new Date(Date.now() - 15_000).toISOString();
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

function makeAgent(overrides: Partial<FleetAgentView> = {}): FleetAgentView {
  return {
    repo: "timfpark/fabrica",
    agent: "octo-agent-alejandro[bot]",
    run_id: "run-1",
    runner_version: "0.1.0",
    status: "active",
    stage: "implementation",
    stage_started_at: new Date(Date.now() - 65_000).toISOString(),
    issue_number: 164,
    pr_number: 210,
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

interface TestLogRecordInput {
  readonly event_id?: string;
  readonly ts?: string;
  readonly level?: components["schemas"]["LogLevel"];
  readonly event?: string;
  readonly repo?: string;
  readonly agent?: string;
  readonly run_id?: string;
  readonly stage?: string | null;
  readonly issue_number?: number | null;
  readonly pr_number?: number | null;
}

function makeLogRecord(overrides: TestLogRecordInput = {}) {
  return {
    telemetry_schema_version: 1,
    event_id: "evt-1",
    ts: "2026-12-13T08:00:00Z",
    level: "info" as const,
    event: "stage.started",
    repo: "timfpark/fabrica",
    agent: "octo-agent-alejandro[bot]",
    run_id: "run-1",
    stage: "implementation",
    issue_number: 164,
    pr_number: null,
    ...overrides,
  };
}

function stubFetch(
  fleetHandler: (
    url: URL,
  ) => FleetAgentsResponse | Response | Promise<Response> | Error,
  handoffHandler?: (
    url: URL,
  ) => HandoffPage | Response | Promise<Response> | Error,
) {
  const healthPayload = makeFreshHealth();
  const fleetUrls: string[] = [];
  const handoffUrls: URL[] = [];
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
          new Response(JSON.stringify(healthPayload), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );
      }

      const handoffs = parsed.pathname === "/v1/fleet/escalations";
      if (handoffs || parsed.pathname === "/v1/fleet/agents") {
        if (handoffs) handoffUrls.push(parsed);
        else fleetUrls.push(`${parsed.pathname}${parsed.search}`);
        const outcome = handoffs
          ? handoffHandler?.(parsed)
          : fleetHandler(parsed);
        if (!outcome)
          return Promise.resolve(new Response("{}", { status: 404 }));
        if (outcome instanceof Error) {
          return Promise.reject(outcome);
        }
        if (outcome instanceof Promise) {
          return outcome;
        }
        if (outcome instanceof Response) {
          return Promise.resolve(outcome);
        }
        return Promise.resolve(
          new Response(JSON.stringify(outcome), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );
      }

      return Promise.resolve(new Response("{}", { status: 404 }));
    });

  return { spy, fleetUrls, handoffUrls };
}

function LocationProbe() {
  const location = useLocation();
  return (
    <output data-testid="location-probe">
      {`${location.pathname}${location.search}`}
    </output>
  );
}

describe("View 1: Live Agent Fleet & Live Event Tail (/)", () => {
  beforeEach(() => {
    StubEventSource.instances = [];
    vi.stubGlobal("EventSource", StubEventSource);
  });

  afterEach(() => {
    vi.unstubAllGlobals();
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  it("renders fleet liveness summary strip, per-(repo, agent) cards, repo badges, links, and redacted errors with zero inline styles", async () => {
    const agents: FleetAgentView[] = [
      makeAgent({
        repo: "timfpark/fabrica",
        agent: "octo-agent-alejandro[bot]",
        status: "active",
        stage: "implementation",
        issue_number: 164,
        pr_number: 210,
        model: "gpt-5.3-codex",
        active_issue_count: 2,
        last_error: "<img src=x onerror=alert(1)> check failed (redacted)",
      }),
      makeAgent({
        repo: "octo/demo",
        agent: "octo-agent-beatriz[bot]",
        status: "idle",
        stage: null,
        stage_started_at: null,
        issue_number: null,
        pr_number: null,
        model: null,
        active_issue_count: 0,
        host_profile: {
          os: "darwin",
          arch: "aarch64",
          cpu_count: 10,
          containerized: false,
        },
      }),
      makeAgent({
        repo: "octo/demo",
        agent: "octo-agent-carlos[bot]",
        status: "unmonitored",
        stage: "draining",
        stage_started_at: null,
        issue_number: null,
        pr_number: null,
        active_issue_count: 0,
      }),
    ];

    stubFetch(() => ({ agents }));

    const { container } = render(
      <MemoryRouter initialEntries={["/"]}>
        <App />
        <LocationProbe />
      </MemoryRouter>,
    );

    const activeCard = await screen.findByRole("article", {
      name: "octo-agent-alejandro[bot] on timfpark/fabrica",
    });

    // Summary strip counts across all five liveness statuses
    expect(screen.getByTestId("fleet-summary-active")).toHaveTextContent("1");
    expect(screen.getByTestId("fleet-summary-idle")).toHaveTextContent("1");
    expect(screen.getByTestId("fleet-summary-stale")).toHaveTextContent("0");
    expect(screen.getByTestId("fleet-summary-offline")).toHaveTextContent("0");
    expect(screen.getByTestId("fleet-summary-unmonitored")).toHaveTextContent(
      "1",
    );

    // Percent-encoded [bot] agent link, in-app issue link, validated external PR link
    const agentLink = within(activeCard).getByRole("link", {
      name: "octo-agent-alejandro[bot]",
    });
    expect(agentLink).toHaveAttribute(
      "href",
      "/agents/octo-agent-alejandro%5Bbot%5D",
    );

    const issueLink = within(activeCard).getByRole("link", { name: "#164" });
    expect(issueLink).toHaveAttribute(
      "href",
      "/issues/164?repo=timfpark%2Ffabrica",
    );

    const prLink = within(activeCard).getByRole("link", { name: "PR #210" });
    expect(prLink).toHaveAttribute(
      "href",
      "https://github.com/timfpark/fabrica/pull/210",
    );
    expect(prLink).toHaveAttribute("target", "_blank");
    expect(prLink).toHaveAttribute("rel", "noopener noreferrer");

    // Stage, model, active_issue_count, host profile, accessible icon + label
    expect(activeCard).toHaveTextContent("Stage 3 · Implementation");
    expect(activeCard).toHaveTextContent("gpt-5.3-codex");
    expect(activeCard).toHaveTextContent("linux/x86_64 · container (8 CPU)");
    expect(activeCard.querySelector("svg[aria-hidden='true']")).not.toBeNull();

    // Redacted last_error rendered strictly as text (no injected <img>)
    expect(activeCard).toHaveTextContent(
      "<img src=x onerror=alert(1)> check failed (redacted)",
    );
    expect(activeCard.querySelector("img")).toBeNull();

    // Idle and Draining cards render properly
    const idleCard = screen.getByRole("article", {
      name: "octo-agent-beatriz[bot] on octo/demo",
    });
    expect(idleCard).toHaveTextContent("darwin/aarch64 · host (10 CPU)");

    const drainingCard = screen.getByRole("article", {
      name: "octo-agent-carlos[bot] on octo/demo",
    });
    expect(drainingCard).toHaveTextContent("Draining");

    // Click-to-scope repo badge updates URL and hides repo badges inside cards
    const repoBadgeButton = within(activeCard).getByRole("button", {
      name: "timfpark/fabrica",
    });
    fireEvent.click(repoBadgeButton);

    await waitFor(() => {
      expect(screen.getByTestId("location-probe")).toHaveTextContent(
        "/?repo=timfpark%2Ffabrica",
      );
    });

    // Zero inline style attributes across View 1
    expect(container.querySelectorAll("[style]")).toHaveLength(0);
  });

  it("passes ?repo= and ?agent= query parameters to GET /v1/fleet/agents", async () => {
    const { fleetUrls } = stubFetch(() => ({
      agents: [makeAgent()],
    }));

    render(
      <MemoryRouter
        initialEntries={[
          "/?repo=timfpark%2Ffabrica&agent=octo-agent-alejandro%5Bbot%5D",
        ]}
      >
        <App />
      </MemoryRouter>,
    );

    await screen.findByRole("article", {
      name: "octo-agent-alejandro[bot] on timfpark/fabrica",
    });

    expect(
      fleetUrls.some(
        (url) =>
          url.includes("repo=timfpark%2Ffabrica") &&
          url.includes("agent=octo-agent-alejandro%5Bbot%5D"),
      ),
    ).toBe(true);
  });

  it("applies live fleet.updated SSE frames and triggers the shell staleness banner when an agent becomes stale or offline", async () => {
    stubFetch(() => ({
      agents: [makeAgent({ status: "active", stage: "readiness" })],
    }));

    render(
      <MemoryRouter initialEntries={["/"]}>
        <App />
      </MemoryRouter>,
    );

    const card = await screen.findByRole("article", {
      name: "octo-agent-alejandro[bot] on timfpark/fabrica",
    });
    expect(card).toHaveTextContent("Stage 2 · Readiness");
    expect(screen.queryByText(/Telemetry attention:/)).not.toBeInTheDocument();

    const sse = StubEventSource.instances[0];
    expect(sse).toBeDefined();

    // Transition agent to stale via live fleet.updated frame
    act(() => {
      sse?.emitNamedEvent(
        SSE_EVENT_FLEET_UPDATED,
        {
          agent: makeAgent({
            status: "stale",
            stage: "ci_fix",
            last_error: "Heartbeat delayed > 90s",
          }),
        },
        "42",
      );
    });

    await waitFor(() => {
      expect(screen.getByTestId("fleet-summary-stale")).toHaveTextContent("1");
      expect(screen.getByTestId("fleet-summary-active")).toHaveTextContent("0");
    });

    expect(card).toHaveTextContent("Stage 5 · CI Fix");
    expect(card).toHaveTextContent("Heartbeat delayed > 90s");

    // Shell staleness banner triggers automatically on stale/offline agents
    const bannerLead = await screen.findByText(/Telemetry attention:/);
    const banner = bannerLead.closest("[role='status']");
    expect(banner).not.toBeNull();
    expect(banner).toHaveTextContent(/1 stale agent/);

    // Transition to offline triggers alert-role danger banner
    act(() => {
      sse?.emitNamedEvent(
        SSE_EVENT_FLEET_UPDATED,
        {
          agent: makeAgent({
            status: "offline",
            stage: null,
          }),
        },
        "43",
      );
    });

    const alertBanner = await screen.findByRole("alert");
    expect(alertBanner).toHaveTextContent(/1 offline agent/);
  });

  it("announces revision warnings separately from liveness and clears them on rollout and reconnect", async () => {
    const observation = {
      default_branch_sha: "b".repeat(40),
      observed_at: new Date().toISOString(),
      restart_pending: false,
      previous_mismatch_at: new Date(Date.now() - 60_000).toISOString(),
    };
    const old = makeAgent({
      revision: { mode: "auto", build_sha: "aaaaaaaaaaaa", observation },
      revision_status: "stale",
      revision_valid_until: new Date(Date.now() + 240_000).toISOString(),
    });
    let agent = old;
    stubFetch(() => ({ agents: [agent] }));
    render(
      <MemoryRouter initialEntries={["/"]}>
        <App />
      </MemoryRouter>,
    );
    const card = await screen.findByRole("article");
    const status = () =>
      within(card).getByRole("status", { name: "Runner revision" });
    expect(status()).toHaveTextContent("Stale build");
    expect(status()).toHaveTextContent(/supervisor/);
    expect(card).toHaveTextContent("aaaaaaaaaaaa");
    expect(card).toHaveTextContent(observation.default_branch_sha);
    expect(
      card.querySelector(`time[datetime="${observation.observed_at}"]`),
    ).not.toBeNull();
    expect(screen.getByTestId("fleet-summary-stale")).toHaveTextContent("0");
    const sse = StubEventSource.instances[0];
    act(() => {
      sse?.emitNamedEvent(SSE_EVENT_FLEET_UPDATED, {
        agent: {
          ...old,
          revision_status: "pending",
          revision: {
            ...old.revision,
            observation: { ...observation, restart_pending: true },
          },
        },
      });
    });
    expect(status()).toHaveTextContent("Restart pending");
    expect(status()).not.toHaveTextContent("Stale build");
    agent = makeAgent({
      run_id: "run-2",
      revision: { mode: "auto", build_sha: "bbbbbbbbbbbb", observation },
      revision_status: "current",
      revision_valid_until: new Date(Date.now() + 300_000).toISOString(),
    });
    act(() => sse?.emitReconnect());
    await waitFor(() => expect(status()).toHaveTextContent("Build matches"));
    expect(card).not.toHaveTextContent("aaaaaaaaaaaa");
  });

  it("never presents legacy, pinned or expired revision evidence as current", () => {
    vi.useFakeTimers();
    const renderCard = (entry: FleetAgentView) => (
      <MemoryRouter>
        <FleetAgentCard
          entry={entry}
          showRepoBadge={false}
          searchParams={new URLSearchParams()}
          onSelectRepo={vi.fn<(repo: string) => void>()}
        />
      </MemoryRouter>
    );
    const { rerender } = render(renderCard(makeAgent()));
    const status = () =>
      screen.getByRole("status", { name: "Runner revision" });
    expect(status()).toHaveTextContent("Revision unknown");
    rerender(
      renderCard(
        makeAgent({ revision: { mode: "pinned", build_sha: "aaaaaaaaaaaa" } }),
      ),
    );
    expect(status()).toHaveTextContent("Pinned");
    rerender(
      renderCard(
        makeAgent({
          revision: {
            mode: "auto",
            build_sha: "aaaaaaaaaaaa",
            observation: {
              observed_at: new Date(Date.now() - 299_000).toISOString(),
              default_branch_sha: "a".repeat(40),
              restart_pending: false,
            },
          },
          revision_status: "current",
          revision_valid_until: new Date(Date.now() + 1000).toISOString(),
        }),
      ),
    );
    expect(status()).toHaveTextContent("Build matches");
    act(() => {
      vi.advanceTimersByTime(2000);
    });
    expect(status()).toHaveTextContent("Revision unknown");
    expect(status()).toHaveTextContent(/expired/);
  });

  it("ticks the live elapsed stage timer every second and pauses while the tab is hidden", async () => {
    vi.useFakeTimers({
      shouldAdvanceTime: false,
      toFake: ["setInterval", "clearInterval", "Date"],
    });
    vi.setSystemTime(new Date("2026-12-13T10:00:00.000Z"));

    let visibilityState: DocumentVisibilityState = "visible";
    Object.defineProperty(document, "visibilityState", {
      configurable: true,
      get: () => visibilityState,
    });

    try {
      stubFetch(() => ({
        agents: [
          makeAgent({
            stage_started_at: "2026-12-13T09:59:50.000Z",
            last_seen_at: "2026-12-13T09:59:58.000Z",
          }),
        ],
      }));

      render(
        <MemoryRouter initialEntries={["/"]}>
          <App />
        </MemoryRouter>,
      );

      const timerEl = await screen.findByTestId("elapsed-stage-timer");
      // Wait for Node's Check phase so React's scheduler-queued passive effects
      // (useElapsedTimer's setInterval registration) flush before advancing fake timers.
      await act(async () => {
        await new Promise<void>((resolve) => {
          setImmediate(resolve);
        });
      });
      expect(timerEl).toHaveTextContent("10s");
      expect(vi.getTimerCount()).toBeGreaterThan(0);

      act(() => {
        vi.advanceTimersByTime(5_000);
      });
      expect(timerEl).toHaveTextContent("15s");

      // Hide tab -> timer pauses
      act(() => {
        visibilityState = "hidden";
        document.dispatchEvent(new Event("visibilitychange"));
        vi.advanceTimersByTime(10_000);
      });
      expect(timerEl).toHaveTextContent("15s");

      // Show tab -> timer immediately catches up to 25s
      act(() => {
        visibilityState = "visible";
        document.dispatchEvent(new Event("visibilitychange"));
      });
      expect(timerEl).toHaveTextContent("25s");
    } finally {
      Reflect.deleteProperty(document, "visibilityState");
    }
  });

  it("keeps a previous handoff separate from active work and the last error", async () => {
    const escalation = makeEscalation({
      stage: "ci_fix",
      reason_code: "max_ci_fix_attempts_exceeded",
      pr_number: 51,
      assigned_to: "maintainer",
      diagnostic_comment: {
        target_kind: "pr",
        target_number: 51,
        comment_id: 99,
      },
      checks: [
        { check_kind: "check_run", check_id: 7, workflow_run_id: 8 },
        { check_kind: "check_run", check_id: 9 },
        { check_kind: "commit_status", check_id: 10 },
      ],
    });
    stubFetch(() => ({
      agents: [
        makeAgent({
          escalation,
          outstanding_escalation_count: 3,
          last_error: "Fetch failed",
        }),
      ],
    }));
    render(
      <MemoryRouter initialEntries={["/?window=7d"]}>
        <App />
      </MemoryRouter>,
    );
    const card = await screen.findByRole("article");
    expect(card).toHaveTextContent("Fetch failed");
    expect(within(card).getByRole("link", { name: "#164" })).toHaveAttribute(
      "href",
      "/issues/164?repo=timfpark%2Ffabrica",
    );
    expect(within(card).getByRole("link", { name: "PR #210" })).toHaveAttribute(
      "href",
      "https://github.com/timfpark/fabrica/pull/210",
    );
    const handoff = within(card).getByRole("note", { name: "Escalation" });
    expect(handoff).toHaveTextContent("Needs attention");
    expect(handoff).toHaveTextContent("Previous work");
    expect(handoff).toHaveTextContent("Assigned to @maintainer");
    expect(handoff).toHaveTextContent("CI repair attempts exhausted");
    expect(handoff).toHaveTextContent("Stage 5 · CI Fix");
    expect(handoff).toHaveTextContent("Inspect the failing checks");
    expect(within(handoff).getByText("12m ago")).toHaveAttribute(
      "datetime",
      escalation.occurred_at,
    );
    expect(within(handoff).getByText("12m ago")).toHaveAttribute(
      "title",
      expect.stringContaining("UTC"),
    );
    const link = (name: string | RegExp) =>
      within(handoff).getByRole("link", { name });
    const github = "https://github.com/timfpark/fabrica";
    expect(link("View escalation on GitHub")).toHaveAttribute(
      "href",
      `${github}/pull/51#issuecomment-99`,
    );
    expect(link("View escalation on GitHub")).toHaveAttribute(
      "rel",
      "noopener noreferrer",
    );
    expect(link("Issue #42 on GitHub")).toHaveAttribute(
      "href",
      `${github}/issues/42`,
    );
    expect(link("PR #51 on GitHub")).toHaveAttribute(
      "href",
      `${github}/pull/51`,
    );
    expect(link("Issue timeline")).toHaveAttribute(
      "href",
      "/issues/42?repo=timfpark%2Ffabrica",
    );
    expect(link("Workflow run #8")).toHaveAttribute(
      "href",
      `${github}/actions/runs/8`,
    );
    expect(link("Check #9")).toHaveAttribute("href", `${github}/runs/9`);
    expect(handoff).not.toHaveTextContent("Check #10");
    expect(
      within(card).getByRole("button", { name: "Show 3 outstanding handoffs" }),
    ).toHaveAttribute("aria-expanded", "false");
  });

  it("loads two PR-only handoffs on demand for just the expanded card and never links to Issues", async () => {
    const first = makeEscalation({
      issue_number: null,
      pr_number: 51,
      stage: "review",
      reason_code: "max_review_failures_exceeded",
      diagnostic_comment: {
        target_kind: "pr",
        target_number: 51,
        comment_id: 91,
      },
    });
    const second = {
      ...first,
      event_id: "pr-52",
      pr_number: 52,
      diagnostic_comment: null,
    };
    const agent = makeAgent({
      escalation: first,
      outstanding_escalation_count: 2,
    });
    const peer = { ...agent, repo: "octo/demo" };
    const { handoffUrls } = stubFetch(
      () => ({ agents: [agent, peer] }),
      () => ({ items: [first, second], total: 2, issue_count: 0 }),
    );
    render(
      <MemoryRouter initialEntries={["/?window=7d"]}>
        <App />
      </MemoryRouter>,
    );
    const card = await screen.findByRole("article", {
      name: `${agent.agent} on ${agent.repo}`,
    });
    const toggle = within(card).getByRole("button", {
      name: /Show 2 outstanding/,
    });
    expect(handoffUrls).toHaveLength(0);
    toggle.focus();
    fireEvent.click(toggle);
    expect(toggle).toHaveFocus();
    expect(toggle).toHaveAttribute("aria-expanded", "true");
    const list = await within(card).findByRole("list", {
      name: "Outstanding handoffs",
    });
    expect(handoffUrls).toHaveLength(1);
    expect(Object.fromEntries(handoffUrls[0]!.searchParams)).toEqual({
      repo: agent.repo,
      agent: agent.agent,
      limit: expect.any(String),
    });
    expect(card).toHaveTextContent("2 total · 0 with an issue");
    expect(
      within(card).queryByRole("link", {
        name: /outstanding issues|Issue timeline/i,
      }),
    ).not.toBeInTheDocument();
    const rows = within(list).getAllByRole("listitem");
    expect(rows).toHaveLength(2);
    expect(rows[0]).toHaveTextContent("Investigate the review failures");
    expect(
      within(rows[0]!).getByRole("link", { name: "View escalation on GitHub" }),
    ).toHaveAttribute(
      "href",
      "https://github.com/timfpark/fabrica/pull/51#issuecomment-91",
    );
    expect(within(rows[1]!).getByRole("link")).toHaveAttribute(
      "href",
      "https://github.com/timfpark/fabrica/pull/52",
    );
    const sse = StubEventSource.instances[0];
    act(() => {
      sse?.emitNamedEvent(SSE_EVENT_FLEET_UPDATED, { agent: peer });
      sse?.emitNamedEvent(SSE_EVENT_FLEET_UPDATED, {
        agent: { ...agent, agent: "other" },
      });
    });
    fireEvent.click(toggle);
    act(() => sse?.emitNamedEvent(SSE_EVENT_FLEET_UPDATED, { agent }));
    expect(toggle).toHaveAttribute("aria-expanded", "false");
    expect(list).not.toBeInTheDocument();
    expect(handoffUrls).toHaveLength(1);
  });

  it("pages mixed handoffs once per original target pair and resets to page one on resync", async () => {
    const pr = makeEscalation({
      event_id: "pr",
      issue_number: null,
      pr_number: 22,
    });
    const dual = makeEscalation({
      pr_number: 32,
      diagnostic_comment: {
        target_kind: "issue",
        target_number: 42,
        comment_id: 97,
      },
    });
    const issue = makeEscalation({ event_id: "issue", issue_number: 77 });
    const agent = makeAgent({
      escalation: pr,
      outstanding_escalation_count: 3,
    });
    const cursor = "older+/=";
    const { handoffUrls } = stubFetch(
      () => ({ agents: [agent] }),
      (url) => ({
        total: 3,
        issue_count: 2,
        ...(url.searchParams.has("cursor")
          ? { items: [dual, issue] }
          : { items: [pr], next_cursor: cursor }),
      }),
    );
    render(
      <MemoryRouter initialEntries={["/?window=7d"]}>
        <App />
      </MemoryRouter>,
    );
    fireEvent.click(
      await screen.findByRole("button", { name: /Show 3 outstanding/ }),
    );
    expect(
      await screen.findByText(/3 total · 2 with an issue/),
    ).toBeInTheDocument();
    expect(
      screen.getByRole("link", {
        name: "View outstanding issues only (filters apply)",
      }),
    ).toHaveAttribute(
      "href",
      "/issues?window=7d&repo=timfpark%2Ffabrica&agent=octo-agent-alejandro%5Bbot%5D&escalation=outstanding",
    );
    fireEvent.click(screen.getByRole("button", { name: "Load more handoffs" }));
    await screen.findByText("Issue #77 on GitHub");
    const list = () =>
      screen.getByRole("list", { name: "Outstanding handoffs" });
    const rows = within(list()).getAllByRole("listitem");
    expect(rows).toHaveLength(3);
    const link = (name: string) => within(rows[1]!).getByRole("link", { name });
    expect(link("Issue #42 on GitHub")).toHaveAttribute(
      "href",
      "https://github.com/timfpark/fabrica/issues/42",
    );
    expect(link("PR #32 on GitHub")).toHaveAttribute(
      "href",
      "https://github.com/timfpark/fabrica/pull/32",
    );
    expect(link("View escalation on GitHub")).toHaveAttribute(
      "href",
      "https://github.com/timfpark/fabrica/issues/42#issuecomment-97",
    );
    expect(screen.queryByText("Load more handoffs")).not.toBeInTheDocument();
    act(() =>
      StubEventSource.instances[0]?.emitNamedEvent(
        SSE_EVENT_STREAM_RESYNC_REQUIRED,
        {
          reason: "lagged",
          replay_window: 256,
          last_event_id: 10,
        },
      ),
    );
    await screen.findByText("Load more handoffs");
    expect(within(list()).getAllByRole("listitem")).toHaveLength(1);
    expect(handoffUrls.map((url) => url.searchParams.get("cursor"))).toEqual([
      null,
      cursor,
      null,
    ]);
  });

  it("supersedes a slow next page when the displayed handoff resolves and returns focus when the last clears", async () => {
    const first = makeEscalation();
    const remaining = makeEscalation({
      event_id: "other",
      issue_number: null,
      pr_number: 66,
    });
    const agent = makeAgent({
      escalation: first,
      outstanding_escalation_count: 2,
    });
    let finish!: (response: Response) => void;
    const pending = new Promise<Response>((resolve) => {
      finish = resolve;
    });
    let page: HandoffPage = {
      items: [first],
      total: 2,
      issue_count: 1,
      next_cursor: "old",
    };
    const { handoffUrls } = stubFetch(
      () => ({ agents: [agent] }),
      (url) => (url.searchParams.has("cursor") ? pending : page),
    );
    render(
      <MemoryRouter>
        <App />
      </MemoryRouter>,
    );
    fireEvent.click(
      await screen.findByRole("button", { name: /Show 2 outstanding/ }),
    );
    fireEvent.click(await screen.findByText("Load more handoffs"));
    expect(
      screen.getByText("Loading outstanding handoffs"),
    ).toBeInTheDocument();
    const update = (escalation: Escalation, count: number) => {
      act(() =>
        StubEventSource.instances[0]?.emitNamedEvent(SSE_EVENT_FLEET_UPDATED, {
          agent: { ...agent, escalation, outstanding_escalation_count: count },
        }),
      );
    };
    page = { items: [remaining], total: 1, issue_count: 0 };
    update(remaining, 1);
    const list = await screen.findByRole("list", {
      name: "Outstanding handoffs",
    });
    expect(list).toHaveTextContent("PR #66 on GitHub");
    await act(async () => {
      finish(Response.json({ items: [remaining], total: 2, issue_count: 1 }));
    });
    expect(screen.queryByText("Issue #42 on GitHub")).not.toBeInTheDocument();
    expect(screen.queryByText("Load more handoffs")).not.toBeInTheDocument();
    within(list).getByRole("link").focus();
    update(
      {
        ...remaining,
        state: "resolved",
        resolved_at: new Date().toISOString(),
      },
      0,
    );
    expect(screen.getByRole("link", { name: agent.agent })).toHaveFocus();
    expect(screen.getByText("Resolved")).toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: /outstanding handoff/ }),
    ).not.toBeInTheDocument();
    expect(list).not.toBeInTheDocument();
    expect(handoffUrls.map((url) => url.searchParams.get("cursor"))).toEqual([
      null,
      "old",
      null,
    ]);
  });

  it("restarts instead of appending to an outdated page when the live total changes", async () => {
    const agent = makeAgent({
      escalation: makeEscalation(),
      outstanding_escalation_count: 2,
    });
    let page: HandoffPage = {
      items: [makeEscalation()],
      total: 2,
      issue_count: 2,
      next_cursor: "old",
    };
    const { handoffUrls } = stubFetch(
      () => ({ agents: [agent] }),
      (url) => (url.searchParams.has("cursor") ? { ...page, items: [] } : page),
    );
    render(
      <MemoryRouter>
        <App />
      </MemoryRouter>,
    );
    fireEvent.click(
      await screen.findByRole("button", { name: /Show 2 outstanding/ }),
    );
    const more = await screen.findByText("Load more handoffs");
    page = {
      items: [makeEscalation({ event_id: "only", issue_number: 77 })],
      total: 1,
      issue_count: 1,
    };
    fireEvent.click(more);
    await screen.findByText("Issue #77 on GitHub");
    const list = screen.getByRole("list", { name: "Outstanding handoffs" });
    expect(list).not.toHaveTextContent("Issue #42");
    expect(handoffUrls.map((url) => url.searchParams.get("cursor"))).toEqual([
      null,
      "old",
      null,
    ]);
  });

  it("retries a failed page, clears the list and cursor on 404 and handles an empty projection", async () => {
    const first = makeEscalation();
    const agent = makeAgent({
      escalation: first,
      outstanding_escalation_count: 2,
    });
    let result: HandoffPage | Response | Error = {
      items: [first],
      total: 2,
      issue_count: 1,
      next_cursor: "next",
    };
    const { handoffUrls } = stubFetch(
      () => ({ agents: [agent] }),
      () => result,
    );
    render(
      <MemoryRouter>
        <App />
      </MemoryRouter>,
    );
    fireEvent.click(
      await screen.findByRole("button", { name: /Show 2 outstanding/ }),
    );
    const more = await screen.findByText("Load more handoffs");
    result = new Error("offline");
    fireEvent.click(more);
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Unable to reach",
    );
    expect(
      screen.getByRole("list", { name: "Outstanding handoffs" }),
    ).toBeInTheDocument();
    result = Response.json({}, { status: 404 });
    fireEvent.click(screen.getByRole("button", { name: "Retry" }));
    await screen.findByText(/HTTP 404/);
    expect(
      screen.queryByRole("list", { name: "Outstanding handoffs" }),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByText(/View outstanding issues/),
    ).not.toBeInTheDocument();
    result = { items: [], total: 0, issue_count: 0 };
    fireEvent.click(screen.getByRole("button", { name: "Retry" }));
    await screen.findByText("No outstanding handoffs");
    expect(handoffUrls.map((url) => url.searchParams.get("cursor"))).toEqual([
      null,
      "next",
      "next",
      null,
    ]);
  });

  it("drops slow handoff results and cursors across repository changes even when the new scope fails", async () => {
    const first = makeEscalation();
    const agent = makeAgent({
      escalation: first,
      outstanding_escalation_count: 2,
    });
    const peer = {
      ...agent,
      repo: "octo/demo",
      escalation: makeEscalation({ issue_number: 77 }),
    };
    let finish!: (response: Response) => void;
    const pending = new Promise<Response>((resolve) => {
      finish = resolve;
    });
    const { handoffUrls } = stubFetch(
      (url) => ({
        agents: [agent, peer].filter(
          (item) =>
            !url.searchParams.has("repo") ||
            item.repo === url.searchParams.get("repo"),
        ),
      }),
      (url) => {
        if (url.searchParams.get("repo") === peer.repo)
          return Response.json({}, { status: 503 });
        if (url.searchParams.has("cursor")) return pending;
        return { items: [first], total: 2, issue_count: 2, next_cursor: "old" };
      },
    );
    render(
      <MemoryRouter initialEntries={["/?repo=timfpark%2Ffabrica"]}>
        <App />
      </MemoryRouter>,
    );
    fireEvent.click(
      await screen.findByRole("button", { name: /Show 2 outstanding/ }),
    );
    fireEvent.click(await screen.findByText("Load more handoffs"));
    fireEvent.change(screen.getByLabelText("Repository"), {
      target: { value: peer.repo },
    });
    fireEvent.click(
      await screen.findByRole("button", { name: /Show 2 outstanding/ }),
    );
    await screen.findByText(/HTTP 503/);
    await act(async () => {
      finish(
        Response.json({
          items: [makeEscalation({ issue_number: 88 })],
          total: 2,
          issue_count: 2,
        }),
      );
    });
    expect(screen.getByRole("article")).toHaveTextContent(
      "Issue #77 on GitHub",
    );
    expect(
      screen.queryByRole("list", { name: "Outstanding handoffs" }),
    ).not.toBeInTheDocument();
    expect(screen.queryByText("Load more handoffs")).not.toBeInTheDocument();
    expect(handoffUrls.map((url) => url.searchParams.get("cursor"))).toEqual([
      null,
      "old",
      null,
    ]);
  });

  it.each([
    {
      code: "feedback_blocked",
      label: "Review feedback blocked",
      step: /blocking reason.*PR review thread/,
    },
    {
      code: "worktree_reconstruct_failed",
      label: "Could not recreate the PR worktree",
      step: /checkout error.*fetch the PR branch.*create a local worktree/,
    },
    {
      code: "ci_failure_unknown",
      label: "Cause of CI failure unclear",
      step: /logs from the failing checks.*default branch.*whether the PR caused the failure/,
    },
    {
      code: "git_push_failed",
      label: "Branch push failed",
      step: /push error.*remote branch.*write access/,
    },
    {
      code: "implementation_blocked",
      label: "Implementation blocked",
      step: /blocking reason on the issue.*missing prerequisite/,
    },
    {
      code: "future_reason",
      label: "Escalation reason unavailable",
      step: /Read the escalation diagnostic on GitHub/,
    },
    {
      code: null,
      label: "Escalation reason unavailable",
      step: /Read the escalation diagnostic on GitHub/,
    },
  ])("shows recovery guidance for $code", ({ code, label, step }) => {
    render(
      <MemoryRouter>
        <FleetEscalation
          entry={makeAgent()}
          summary={makeEscalation({ reason_code: code })}
        />
      </MemoryRouter>,
    );
    const note = screen.getByRole("note", { name: "Escalation" });
    expect(note).toHaveTextContent(label);
    expect(note).toHaveTextContent(step);
    expect(note).not.toHaveTextContent(/needs-human|needs-clarification/);
  });

  it("uses only original targets for issue-only and PR-only updates, including unsafe or missing diagnostics", async () => {
    const escalation = makeEscalation({
      issue_number: 164,
      diagnostic_comment: {
        target_kind: "issue",
        target_number: 164,
        comment_id: 88,
      },
    });
    stubFetch(() => ({ agents: [makeAgent({ escalation })] }));
    render(
      <MemoryRouter>
        <App />
      </MemoryRouter>,
    );
    const handoff = await screen.findByRole("note", { name: "Escalation" });
    expect(handoff).toHaveTextContent("Current work");
    expect(handoff).toHaveTextContent("Answer the readiness questions");
    expect(handoff).not.toHaveTextContent("PR #");
    expect(
      within(handoff).getByRole("link", { name: "View escalation on GitHub" }),
    ).toHaveAttribute(
      "href",
      "https://github.com/timfpark/fabrica/issues/164#issuecomment-88",
    );

    const update = (changes: Partial<Escalation>) => {
      act(() =>
        StubEventSource.instances[0]?.emitNamedEvent(SSE_EVENT_FLEET_UPDATED, {
          agent: makeAgent({ escalation: makeEscalation(changes) }),
        }),
      );
    };
    update({
      issue_number: null,
      pr_number: 51,
      reason_code: "max_review_failures_exceeded",
      stage: "review",
      diagnostic_comment: {
        target_kind: "pr",
        target_number: 210,
        comment_id: 77,
      },
    });
    const note = () => screen.getByRole("note", { name: "Escalation" });
    expect(note()).toHaveTextContent("Investigate the review failures");
    expect(within(note()).getAllByRole("link")).toHaveLength(1);
    expect(
      within(note()).getByRole("link", { name: "PR #51 on GitHub" }),
    ).toHaveAttribute("href", "https://github.com/timfpark/fabrica/pull/51");
    update({
      reason_code: "future_reason",
      diagnostic_comment: {
        target_kind: "issue",
        target_number: 42,
        comment_id: Number.MAX_SAFE_INTEGER + 1,
      },
      checks: [{ check_kind: "check_run", check_id: -1, workflow_run_id: 0 }],
    });
    expect(note()).toHaveTextContent("Read the escalation diagnostic");
    expect(within(note()).getAllByRole("link")).toHaveLength(2);
    expect(note()).not.toHaveTextContent("View escalation on GitHub");
    update({ state: "unknown", issue_number: null, reason_code: null });
    expect(note()).toHaveTextContent("Status unknown");
    expect(note()).not.toHaveTextContent("Needs attention");
    expect(within(note()).queryByRole("link")).not.toBeInTheDocument();
  });

  it("expires only dated resolutions at the original 15-minute deadline, even across reloads", () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-12-13T10:00:00Z"));
    const card = (escalation: Escalation) => (
      <MemoryRouter>
        <FleetAgentCard
          entry={makeAgent({ status: "offline", escalation })}
          showRepoBadge={false}
          onSelectRepo={vi.fn<(repo: string) => void>()}
          searchParams={new URLSearchParams()}
        />
      </MemoryRouter>
    );
    const old = makeEscalation({ occurred_at: "2026-11-01T00:00:00Z" });
    const view = render(card(old));
    expect(screen.getByText("Needs attention")).toBeInTheDocument();
    const resolved = {
      ...old,
      state: "resolved" as const,
      resolved_at: "2026-12-13T09:46:00Z",
    };
    view.rerender(card(resolved));
    expect(screen.getByText("Resolved")).toBeInTheDocument();
    expect(screen.getByText("14m ago")).toHaveAttribute(
      "datetime",
      resolved.resolved_at,
    );
    expect(screen.queryByText("Next step:")).not.toBeInTheDocument();
    view.unmount();
    act(() => {
      vi.advanceTimersByTime(59_500);
    });
    const reloaded = render(card(resolved));
    expect(screen.getByText("Resolved")).toBeInTheDocument();
    act(() => {
      vi.advanceTimersByTime(500);
    });
    expect(screen.queryByRole("note")).not.toBeInTheDocument();
    reloaded.unmount();
    const afterExpiry = render(card(resolved));
    expect(screen.queryByRole("note")).not.toBeInTheDocument();
    afterExpiry.rerender(card({ ...resolved, resolved_at: null }));
    act(() => {
      vi.advanceTimersByTime(16 * 60_000);
    });
    expect(screen.getByRole("note")).toHaveTextContent("Time unavailable");
  });

  it("keeps an outstanding handoff received during initial hydration in its repo and agent scope", async () => {
    const agent = makeAgent();
    let resolveSnapshot: ((response: Response) => void) | null = null;
    stubFetch((url) => {
      if (!url.searchParams.has("repo")) {
        return { agents: [agent] };
      }
      return new Promise<Response>((resolve) => {
        resolveSnapshot = resolve;
      });
    });
    render(
      <MemoryRouter
        initialEntries={[
          "/?repo=timfpark%2Ffabrica&agent=octo-agent-alejandro%5Bbot%5D",
        ]}
      >
        <App />
      </MemoryRouter>,
    );
    await waitFor(() => expect(StubEventSource.instances).toHaveLength(1));
    const sse = StubEventSource.instances[0];
    const updated = { ...agent, escalation: makeEscalation() };
    act(() => {
      sse?.emitNamedEvent(SSE_EVENT_FLEET_UPDATED, { agent: updated });
      sse?.emitNamedEvent(SSE_EVENT_FLEET_UPDATED, {
        agent: { ...updated, repo: "octo/demo" },
      });
      sse?.emitNamedEvent(SSE_EVENT_FLEET_UPDATED, {
        agent: { ...updated, agent: "octo-agent-beatriz[bot]" },
      });
    });
    expect(screen.getByText("Loading live agent fleet")).toBeInTheDocument();
    expect(screen.queryByRole("article")).not.toBeInTheDocument();

    await act(async () => {
      resolveSnapshot!(Response.json({ agents: [agent] }));
    });
    const card = screen.getByRole("article");
    expect(card).toHaveAccessibleName(`${agent.agent} on ${agent.repo}`);
    expect(card).toHaveTextContent("Needs attention");
    expect(card).toHaveTextContent("Issue #42 on GitHub");
  });

  it.each(["reconnect", "resync"])(
    "keeps the latest resolution when a stale %s snapshot arrives",
    async (reason) => {
      const escalation = makeEscalation();
      const agent = makeAgent({ escalation });
      const peer = makeAgent({ agent: "octo-agent-beatriz[bot]" });
      let resolveRefresh: ((response: Response) => void) | null = null;
      let refreshing = false;
      stubFetch((url) => {
        if (!refreshing || !url.searchParams.has("repo")) {
          return { agents: [agent] };
        }
        return new Promise<Response>((resolve) => {
          resolveRefresh = resolve;
        });
      });
      render(
        <MemoryRouter initialEntries={["/?repo=timfpark%2Ffabrica"]}>
          <App />
        </MemoryRouter>,
      );
      const card = await screen.findByRole("article");
      expect(card).toHaveTextContent("Needs attention");
      refreshing = true;
      const sse = StubEventSource.instances[0];
      act(() => {
        if (reason === "reconnect") {
          sse?.emitReconnect();
        } else {
          sse?.emitNamedEvent(SSE_EVENT_STREAM_RESYNC_REQUIRED, {
            reason: "lagged",
            replay_window: 256,
            last_event_id: 10,
          });
        }
      });
      await waitFor(() => expect(resolveRefresh).not.toBeNull());
      act(() => {
        sse?.emitNamedEvent(SSE_EVENT_FLEET_UPDATED, { agent });
        sse?.emitNamedEvent(SSE_EVENT_FLEET_UPDATED, {
          agent: {
            ...agent,
            escalation: {
              ...escalation,
              state: "resolved",
              resolved_at: new Date().toISOString(),
            },
          },
        });
      });
      expect(card).toHaveTextContent("Resolved");

      await act(async () => {
        resolveRefresh!(Response.json({ agents: [agent, peer] }));
      });
      expect(screen.getAllByRole("article")).toHaveLength(2);
      expect(card).toHaveTextContent("Resolved");
      expect(card).not.toHaveTextContent("Needs attention");
    },
  );

  it("recovers fleet state via REST snapshot on stream.resync_required", async () => {
    const escalation = makeEscalation();
    let callCount = 0;
    stubFetch(() => {
      callCount += 1;
      if (callCount <= 2) {
        return {
          agents: [makeAgent({ stage: "readiness", escalation })],
        };
      }
      return {
        agents: [
          makeAgent({
            stage: "review",
            pr_number: 305,
            escalation: {
              ...escalation,
              state: "resolved",
              resolved_at: new Date().toISOString(),
            },
          }),
        ],
      };
    });

    render(
      <MemoryRouter initialEntries={["/"]}>
        <App />
      </MemoryRouter>,
    );

    const card = await screen.findByRole("article", {
      name: "octo-agent-alejandro[bot] on timfpark/fabrica",
    });
    expect(card).toHaveTextContent("Stage 2 · Readiness");
    expect(card).toHaveTextContent("Needs attention");

    const sse = StubEventSource.instances[0];
    act(() => {
      sse?.emitNamedEvent(SSE_EVENT_STREAM_RESYNC_REQUIRED, {
        reason: "projection_topic_reconnect",
        replay_window: 256,
        last_event_id: 10,
      });
    });

    await waitFor(() => {
      expect(card).toHaveTextContent("Stage 4 · Review");
      expect(card).toHaveTextContent("Resolved");
      expect(card).toHaveTextContent("Issue #42 on GitHub");
      expect(card).not.toHaveTextContent("Needs attention");
      expect(
        within(card).getByRole("link", { name: "PR #305" }),
      ).toBeInTheDocument();
    });
  });

  it("bounds the collapsible Live Event Tail to 100 events and filters by repository, agent, stage, and level", async () => {
    stubFetch(() => ({
      agents: [
        makeAgent({
          repo: "timfpark/fabrica",
          agent: "octo-agent-alejandro[bot]",
        }),
        makeAgent({
          repo: "octo/demo",
          agent: "octo-agent-beatriz[bot]",
        }),
      ],
    }));

    render(
      <MemoryRouter initialEntries={["/"]}>
        <App />
      </MemoryRouter>,
    );

    await screen.findByRole("article", {
      name: "octo-agent-alejandro[bot] on timfpark/fabrica",
    });

    const sse = StubEventSource.instances[0];
    expect(sse).toBeDefined();

    // Emit 115 events -> memory buffer must stay bounded at 100 (newest 100 retained)
    act(() => {
      for (let seq = 1; seq <= MAX_LIVE_TAIL_EVENTS + 15; seq += 1) {
        const isSecondRepo = seq % 2 === 0;
        const level =
          seq === MAX_LIVE_TAIL_EVENTS + 15
            ? "error"
            : seq % 5 === 0
              ? "warn"
              : "info";
        const stage = seq % 3 === 0 ? "review" : "implementation";
        sse?.emitNamedEvent(
          SSE_EVENT_TELEMETRY_EVENT,
          {
            seq,
            record: makeLogRecord({
              event_id: `evt-${seq}`,
              event:
                seq === MAX_LIVE_TAIL_EVENTS + 15
                  ? "issue.escalated"
                  : `stage.tick.${seq}`,
              repo: isSecondRepo ? "octo/demo" : "timfpark/fabrica",
              agent: isSecondRepo
                ? "octo-agent-beatriz[bot]"
                : "octo-agent-alejandro[bot]",
              stage,
              level,
            }),
          },
          String(seq),
        );
      }
    });

    const countBadge = screen.getByTestId("live-tail-count");
    expect(countBadge).toHaveTextContent("100 / 100 (max 100)");

    const eventList = screen.getByRole("list", {
      name: "Live telemetry events",
    });
    expect(within(eventList).getAllByRole("listitem")).toHaveLength(100);
    // Newest event retained, oldest dropped
    expect(within(eventList).getByText("issue.escalated")).toBeInTheDocument();
    expect(
      within(eventList).queryByText("stage.tick.1"),
    ).not.toBeInTheDocument();
    expect(
      within(eventList).queryByText("stage.tick.15"),
    ).not.toBeInTheDocument();
    expect(within(eventList).getByText("stage.tick.16")).toBeInTheDocument();

    // Raw events belong only in the tail, never in the projected handoff.
    const alejandroCard = screen.getByRole("article", {
      name: "octo-agent-alejandro[bot] on timfpark/fabrica",
    });
    expect(within(alejandroCard).queryByRole("note")).not.toBeInTheDocument();
    expect(alejandroCard).not.toHaveTextContent("issue.escalated");

    // Repository badges visible inside event rows in All repositories mode
    expect(
      within(eventList).getAllByRole("button", { name: "octo/demo" }).length,
    ).toBeGreaterThan(0);

    // Filter by level = error -> only seq 115 matches
    fireEvent.change(screen.getByLabelText("Event level"), {
      target: { value: "error" },
    });
    expect(within(eventList).getAllByRole("listitem")).toHaveLength(1);
    expect(countBadge).toHaveTextContent("1 / 100 (max 100)");

    // Reset filters -> back to 100
    fireEvent.click(screen.getByRole("button", { name: "Reset filters" }));
    expect(within(eventList).getAllByRole("listitem")).toHaveLength(100);

    // Filter controls use a semantic <fieldset> (avoiding prohibited aria-label on generic <div>).
    expect(
      screen.getByRole("group", { name: "Live event filters" }),
    ).toBeInTheDocument();

    // Filter by repo + agent + stage
    fireEvent.change(screen.getByLabelText("Event repo"), {
      target: { value: "octo/demo" },
    });
    fireEvent.change(screen.getByLabelText("Event agent"), {
      target: { value: "octo-agent-beatriz[bot]" },
    });
    fireEvent.change(screen.getByLabelText("Event stage"), {
      target: { value: "review" },
    });

    const filteredRows = within(eventList).getAllByRole("listitem");
    expect(filteredRows.length).toBeGreaterThan(0);
    expect(filteredRows.length).toBeLessThan(100);
    for (const row of filteredRows) {
      expect(row).toHaveTextContent("octo/demo");
      expect(row).toHaveTextContent("octo-agent-beatriz[bot]");
      expect(row).toHaveTextContent("Stage 4 · Review");
    }

    // Collapsible toggle hides and restores body
    const collapseButton = screen.getByRole("button", { name: "Collapse" });
    expect(collapseButton).toHaveAttribute("aria-expanded", "true");
    fireEvent.click(collapseButton);
    expect(screen.getByRole("button", { name: "Expand" })).toHaveAttribute(
      "aria-expanded",
      "false",
    );
    expect(
      screen.queryByRole("list", { name: "Live telemetry events" }),
    ).not.toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "Expand" }));
    expect(
      screen.getByRole("list", { name: "Live telemetry events" }),
    ).toBeInTheDocument();
  });

  it("scopes projected handoffs and reconciles live tail dropdowns when the global repo narrows or switches", async () => {
    const allAgents: FleetAgentView[] = [
      makeAgent({
        repo: "timfpark/fabrica",
        agent: "octo-agent-alejandro[bot]",
        escalation: makeEscalation({ reason_code: "budget_exceeded" }),
      }),
      makeAgent({
        repo: "octo/demo",
        agent: "octo-agent-beatriz[bot]",
      }),
    ];

    stubFetch((url) => {
      const repoParam = url.searchParams.get("repo");
      const agentParam = url.searchParams.get("agent");
      return {
        agents: allAgents.filter(
          (entry) =>
            (repoParam === null || entry.repo === repoParam) &&
            (agentParam === null || entry.agent === agentParam),
        ),
      };
    });

    render(
      <MemoryRouter initialEntries={["/"]}>
        <App />
        <LocationProbe />
      </MemoryRouter>,
    );

    const alejandroCard = await screen.findByRole("article", {
      name: "octo-agent-alejandro[bot] on timfpark/fabrica",
    });
    const beatrizCard = await screen.findByRole("article", {
      name: "octo-agent-beatriz[bot] on octo/demo",
    });

    const sse = StubEventSource.instances[0];
    expect(sse).toBeDefined();

    act(() => {
      sse?.emitNamedEvent(
        SSE_EVENT_TELEMETRY_EVENT,
        {
          seq: 1,
          record: makeLogRecord({
            event_id: "evt-fabrica-1",
            event: "issue.escalated",
            repo: "timfpark/fabrica",
            agent: "octo-agent-alejandro[bot]",
            stage: "implementation",
            level: "warn",
          }),
        },
        "1",
      );
      sse?.emitNamedEvent(
        SSE_EVENT_TELEMETRY_EVENT,
        {
          seq: 2,
          record: makeLogRecord({
            event_id: "evt-demo-1",
            event: "pr.escalated",
            repo: "octo/demo",
            agent: "octo-agent-beatriz[bot]",
            stage: "review",
            level: "error",
          }),
        },
        "2",
      );
    });

    expect(alejandroCard).toHaveTextContent("Compare cumulative AI spend");
    expect(beatrizCard).not.toHaveTextContent("pr.escalated");
    expect(screen.getByTestId("live-tail-count")).toHaveTextContent(
      "2 / 2 (max 100)",
    );

    // Select local tail filters pointing at octo/demo + beatriz before narrowing global repo
    const eventRepoSelect =
      screen.getByLabelText<HTMLSelectElement>("Event repo");
    const eventAgentSelect =
      screen.getByLabelText<HTMLSelectElement>("Event agent");
    fireEvent.change(eventRepoSelect, { target: { value: "octo/demo" } });
    fireEvent.change(eventAgentSelect, {
      target: { value: "octo-agent-beatriz[bot]" },
    });
    expect(screen.getByTestId("live-tail-count")).toHaveTextContent(
      "1 / 2 (max 100)",
    );

    // Narrow global repo scope to timfpark/fabrica by clicking the card's repo badge
    fireEvent.click(
      within(alejandroCard).getByRole("button", { name: "timfpark/fabrica" }),
    );

    await waitFor(() => {
      expect(screen.getByTestId("location-probe")).toHaveTextContent(
        "/?repo=timfpark%2Ffabrica",
      );
    });

    // Out-of-scope octo/demo event is removed and local filters no longer hold stale values
    expect(screen.getByTestId("live-tail-count")).toHaveTextContent(
      "1 / 1 (max 100)",
    );
    const eventList = screen.getByRole("list", {
      name: "Live telemetry events",
    });
    expect(within(eventList).getAllByRole("listitem")).toHaveLength(1);
    expect(within(eventList).getByText("issue.escalated")).toBeInTheDocument();
    expect(
      within(eventList).queryByText("pr.escalated"),
    ).not.toBeInTheDocument();

    expect(eventRepoSelect.value).toBe("");
    expect(eventAgentSelect.value).toBe("");
    expect(
      Array.from(eventRepoSelect.options).map((option) => option.value),
    ).not.toContain("octo/demo");
    expect(
      Array.from(eventAgentSelect.options).map((option) => option.value),
    ).not.toContain("octo-agent-beatriz[bot]");

    // In-scope escalation remains on Alejandro's card
    expect(
      screen.getByRole("article", {
        name: "octo-agent-alejandro[bot] on timfpark/fabrica",
      }),
    ).toHaveTextContent("Issue credit budget exceeded");

    // Switching global repo to octo/demo drops timfpark/fabrica events and handoffs.
    const globalRepoSelect =
      screen.getByLabelText<HTMLSelectElement>("Repository");
    fireEvent.change(globalRepoSelect, { target: { value: "octo/demo" } });

    await waitFor(() => {
      expect(screen.getByTestId("location-probe")).toHaveTextContent(
        "/?repo=octo%2Fdemo",
      );
    });

    expect(screen.getByTestId("live-tail-count")).toHaveTextContent(
      "0 / 0 (max 100)",
    );
    expect(
      screen.getByText("Waiting for live telemetry events"),
    ).toBeInTheDocument();

    const switchedBeatrizCard = await screen.findByRole("article", {
      name: "octo-agent-beatriz[bot] on octo/demo",
    });
    expect(switchedBeatrizCard).not.toHaveTextContent("Needs attention");
    expect(switchedBeatrizCard).not.toHaveTextContent("pr.escalated");
  });

  it("keeps handoffs on the correct repo and reconciles live tail dropdowns when the global agent narrows or switches", async () => {
    const allAgents: FleetAgentView[] = [
      makeAgent({
        repo: "timfpark/fabrica",
        agent: "octo-agent-alejandro[bot]",
      }),
      makeAgent({
        repo: "octo/demo",
        agent: "octo-agent-alejandro[bot]",
        escalation: makeEscalation({
          reason_code: "conflict_unresolvable",
          stage: "conflict_resolution",
        }),
      }),
      makeAgent({
        repo: "octo/other",
        agent: "octo-agent-beatriz[bot]",
      }),
    ];

    stubFetch((url) => {
      const repoParam = url.searchParams.get("repo");
      const agentParam = url.searchParams.get("agent");
      return {
        agents: allAgents.filter(
          (entry) =>
            (repoParam === null || entry.repo === repoParam) &&
            (agentParam === null || entry.agent === agentParam),
        ),
      };
    });

    render(
      <MemoryRouter initialEntries={["/"]}>
        <App />
        <LocationProbe />
      </MemoryRouter>,
    );

    await screen.findByRole("article", {
      name: "octo-agent-beatriz[bot] on octo/other",
    });

    const sse = StubEventSource.instances[0];
    expect(sse).toBeDefined();

    act(() => {
      sse?.emitNamedEvent(
        SSE_EVENT_TELEMETRY_EVENT,
        {
          seq: 10,
          record: makeLogRecord({
            event_id: "evt-alej-fabrica",
            event: "stage.started",
            repo: "timfpark/fabrica",
            agent: "octo-agent-alejandro[bot]",
          }),
        },
        "10",
      );
      sse?.emitNamedEvent(
        SSE_EVENT_TELEMETRY_EVENT,
        {
          seq: 11,
          record: makeLogRecord({
            event_id: "evt-alej-demo",
            event: "issue.escalated",
            repo: "octo/demo",
            agent: "octo-agent-alejandro[bot]",
          }),
        },
        "11",
      );
      sse?.emitNamedEvent(
        SSE_EVENT_TELEMETRY_EVENT,
        {
          seq: 12,
          record: makeLogRecord({
            event_id: "evt-beatriz-other",
            event: "review.escalated",
            repo: "octo/other",
            agent: "octo-agent-beatriz[bot]",
          }),
        },
        "12",
      );
    });

    expect(screen.getByTestId("live-tail-count")).toHaveTextContent(
      "3 / 3 (max 100)",
    );

    // Select local tail filters pointing at octo/other + beatriz
    const eventRepoSelect =
      screen.getByLabelText<HTMLSelectElement>("Event repo");
    const eventAgentSelect =
      screen.getByLabelText<HTMLSelectElement>("Event agent");
    fireEvent.change(eventRepoSelect, { target: { value: "octo/other" } });
    fireEvent.change(eventAgentSelect, {
      target: { value: "octo-agent-beatriz[bot]" },
    });
    expect(screen.getByTestId("live-tail-count")).toHaveTextContent(
      "1 / 3 (max 100)",
    );

    // Narrow global agent scope to alejandro via FilterToolbar
    const globalAgentSelect = screen.getByLabelText<HTMLSelectElement>("Agent");
    fireEvent.change(globalAgentSelect, {
      target: { value: "octo-agent-alejandro[bot]" },
    });

    await waitFor(() => {
      expect(screen.getByTestId("location-probe")).toHaveTextContent(
        "/?agent=octo-agent-alejandro%5Bbot%5D",
      );
    });

    // Beatriz's event is removed and both stale local filters are cleared
    expect(screen.getByTestId("live-tail-count")).toHaveTextContent(
      "2 / 2 (max 100)",
    );
    const eventList = screen.getByRole("list", {
      name: "Live telemetry events",
    });
    expect(within(eventList).getAllByRole("listitem")).toHaveLength(2);
    expect(
      within(eventList).queryByText("review.escalated"),
    ).not.toBeInTheDocument();
    expect(eventRepoSelect.value).toBe("");
    expect(eventAgentSelect.value).toBe("");
    expect(
      Array.from(eventRepoSelect.options).map((option) => option.value),
    ).not.toContain("octo/other");
    expect(
      Array.from(eventAgentSelect.options).map((option) => option.value),
    ).not.toContain("octo-agent-beatriz[bot]");

    expect(
      screen.getByRole("article", {
        name: "octo-agent-alejandro[bot] on octo/demo",
      }),
    ).toHaveTextContent("resolve any conflicts");
    expect(
      screen.getByRole("article", {
        name: "octo-agent-alejandro[bot] on timfpark/fabrica",
      }),
    ).not.toHaveTextContent("Needs attention");

    // Switching global agent to beatriz removes alejandro's events and handoff.
    fireEvent.change(globalAgentSelect, {
      target: { value: "octo-agent-beatriz[bot]" },
    });

    await waitFor(() => {
      expect(screen.getByTestId("location-probe")).toHaveTextContent(
        "/?agent=octo-agent-beatriz%5Bbot%5D",
      );
    });

    expect(screen.getByTestId("live-tail-count")).toHaveTextContent(
      "0 / 0 (max 100)",
    );
    const switchedBeatrizCard = await screen.findByRole("article", {
      name: "octo-agent-beatriz[bot] on octo/other",
    });
    expect(switchedBeatrizCard).not.toHaveTextContent("Needs attention");
    expect(switchedBeatrizCard).not.toHaveTextContent("review.escalated");
  });

  it("renders error state with retry recovery and empty state cleanly", async () => {
    let fail = true;
    stubFetch(() => {
      if (fail) {
        return new Error("connection refused");
      }
      return { agents: [] };
    });

    render(
      <MemoryRouter initialEntries={["/"]}>
        <App />
      </MemoryRouter>,
    );

    const errorAlert = await screen.findByRole("alert");
    expect(errorAlert).toHaveTextContent(/Unable to load live agent fleet/);

    fail = false;
    fireEvent.click(screen.getByRole("button", { name: "Retry" }));

    await waitFor(() => {
      expect(
        screen.getByText("No agents reporting for this scope"),
      ).toBeInTheDocument();
    });
  });

  it("ignores fleet updates after a 404 until a successful snapshot loads, even an empty one", async () => {
    const agent = makeAgent();
    let missing = true;
    stubFetch((url) => {
      if (!url.searchParams.has("repo")) return { agents: [agent] };
      return missing ? new Response("{}", { status: 404 }) : { agents: [] };
    });
    render(
      <MemoryRouter initialEntries={["/?repo=timfpark%2Ffabrica"]}>
        <App />
      </MemoryRouter>,
    );
    const alert = await screen.findByRole("alert");
    const sse = StubEventSource.instances[0]!;
    act(() => sse.emitNamedEvent(SSE_EVENT_FLEET_UPDATED, { agent }));
    expect(alert).toHaveTextContent("Unable to load fleet agents (HTTP 404)");
    expect(screen.queryByRole("article")).not.toBeInTheDocument();
    expect(screen.getByTestId("fleet-summary-active")).toHaveTextContent("0");

    missing = false;
    fireEvent.click(within(alert).getByRole("button", { name: "Retry" }));
    await screen.findByText("No agents reporting for this scope");
    act(() => sse.emitNamedEvent(SSE_EVENT_FLEET_UPDATED, { agent }));
    expect(screen.getByRole("article")).toHaveAccessibleName(
      `${agent.agent} on ${agent.repo}`,
    );
  });

  it("resets to loading on scope changes and applies only matching frames when the scoped snapshot resolves", async () => {
    const alejandro = makeAgent({
      repo: "timfpark/fabrica",
      agent: "octo-agent-alejandro[bot]",
      status: "active",
    });
    const beatriz = makeAgent({
      repo: "octo/demo",
      agent: "octo-agent-beatriz[bot]",
      status: "idle",
      stage: null,
      stage_started_at: null,
      issue_number: null,
      pr_number: null,
    });
    const carlos = makeAgent({
      repo: "octo/demo",
      agent: "octo-agent-carlos[bot]",
      status: "stale",
      stage: "review",
      issue_number: 42,
      pr_number: null,
    });

    let resolveDemoFetch: ((response: Response) => void) | null = null;
    let resolveAgentFetch: ((response: Response) => void) | null = null;

    stubFetch((url) => {
      const repoParam = url.searchParams.get("repo");
      const agentParam = url.searchParams.get("agent");
      if (
        repoParam === "octo/demo" &&
        agentParam === "octo-agent-beatriz[bot]"
      ) {
        return new Promise<Response>((resolve) => {
          resolveAgentFetch = resolve;
        });
      }
      if (repoParam === "octo/demo" && agentParam === null) {
        return new Promise<Response>((resolve) => {
          resolveDemoFetch = resolve;
        });
      }
      return { agents: [alejandro, beatriz, carlos] };
    });

    render(
      <MemoryRouter initialEntries={["/"]}>
        <App />
        <LocationProbe />
      </MemoryRouter>,
    );

    await screen.findByRole("article", {
      name: "octo-agent-alejandro[bot] on timfpark/fabrica",
    });
    expect(screen.getByTestId("fleet-summary-active")).toHaveTextContent("1");
    expect(screen.getByTestId("fleet-summary-idle")).toHaveTextContent("1");
    expect(screen.getByTestId("fleet-summary-stale")).toHaveTextContent("1");

    // Narrow global repository filter to octo/demo while its fetch stays pending
    const globalRepoSelect =
      screen.getByLabelText<HTMLSelectElement>("Repository");
    fireEvent.change(globalRepoSelect, { target: { value: "octo/demo" } });

    await waitFor(() => {
      expect(screen.getByTestId("location-probe")).toHaveTextContent(
        "/?repo=octo%2Fdemo",
      );
    });

    // Previous-scope cards and counts disappear immediately while loading
    expect(screen.getByText("Loading live agent fleet")).toBeInTheDocument();
    expect(
      screen.queryByRole("article", {
        name: "octo-agent-alejandro[bot] on timfpark/fabrica",
      }),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole("article", {
        name: "octo-agent-beatriz[bot] on octo/demo",
      }),
    ).not.toBeInTheDocument();
    expect(screen.getByTestId("fleet-summary-active")).toHaveTextContent("0");
    expect(screen.getByTestId("fleet-summary-idle")).toHaveTextContent("0");
    expect(screen.getByTestId("fleet-summary-stale")).toHaveTextContent("0");

    // Interleaved fleet.updated SSE frames on the active stream must not mix scopes or exit loading
    const demoStream = StubEventSource.instances.find(
      (instance) => !instance.closed,
    );
    expect(demoStream).toBeDefined();
    expect(demoStream?.url).toContain("repo=octo%2Fdemo");

    act(() => {
      demoStream?.emitNamedEvent(
        SSE_EVENT_FLEET_UPDATED,
        {
          agent: makeAgent({
            repo: "octo/demo",
            agent: "octo-agent-beatriz[bot]",
            status: "active",
            stage: "review",
          }),
        },
        "101",
      );
      demoStream?.emitNamedEvent(
        SSE_EVENT_FLEET_UPDATED,
        {
          agent: makeAgent({
            repo: "timfpark/fabrica",
            agent: "octo-agent-alejandro[bot]",
            status: "stale",
          }),
        },
        "102",
      );
    });

    expect(screen.getByText("Loading live agent fleet")).toBeInTheDocument();
    expect(
      screen.queryByRole("article", {
        name: "octo-agent-alejandro[bot] on timfpark/fabrica",
      }),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole("article", {
        name: "octo-agent-beatriz[bot] on octo/demo",
      }),
    ).not.toBeInTheDocument();
    expect(screen.getByTestId("fleet-summary-active")).toHaveTextContent("0");
    expect(screen.getByTestId("fleet-summary-idle")).toHaveTextContent("0");

    // Resolve the scoped octo/demo snapshot
    expect(resolveDemoFetch).not.toBeNull();
    await act(async () => {
      resolveDemoFetch!(
        new Response(JSON.stringify({ agents: [beatriz, carlos] }), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        }),
      );
      await Promise.resolve();
    });

    expect(
      await screen.findByRole("article", {
        name: "octo-agent-beatriz[bot] on octo/demo",
      }),
    ).toBeInTheDocument();
    expect(
      screen.getByRole("article", {
        name: "octo-agent-carlos[bot] on octo/demo",
      }),
    ).toBeInTheDocument();
    expect(
      screen.queryByRole("article", {
        name: "octo-agent-alejandro[bot] on timfpark/fabrica",
      }),
    ).not.toBeInTheDocument();
    expect(screen.getByTestId("fleet-summary-active")).toHaveTextContent("1");
    expect(screen.getByTestId("fleet-summary-idle")).toHaveTextContent("0");
    expect(screen.getByTestId("fleet-summary-stale")).toHaveTextContent("1");

    // Leave a repository refresh in flight across the agent scope change.
    resolveDemoFetch = null;
    act(() => {
      demoStream?.emitNamedEvent(SSE_EVENT_STREAM_RESYNC_REQUIRED, {
        reason: "lagged",
        replay_window: 256,
        last_event_id: 102,
      });
    });
    await waitFor(() => expect(resolveDemoFetch).not.toBeNull());
    act(() => {
      demoStream?.emitNamedEvent(SSE_EVENT_FLEET_UPDATED, { agent: carlos });
    });

    // Narrow global agent filter to beatriz while its fetch stays pending
    const globalAgentSelect = screen.getByLabelText<HTMLSelectElement>("Agent");
    fireEvent.change(globalAgentSelect, {
      target: { value: "octo-agent-beatriz[bot]" },
    });

    await waitFor(() => {
      expect(screen.getByTestId("location-probe")).toHaveTextContent(
        "/?repo=octo%2Fdemo&agent=octo-agent-beatriz%5Bbot%5D",
      );
    });

    expect(screen.getByText("Loading live agent fleet")).toBeInTheDocument();
    expect(
      screen.queryByRole("article", {
        name: "octo-agent-beatriz[bot] on octo/demo",
      }),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole("article", {
        name: "octo-agent-carlos[bot] on octo/demo",
      }),
    ).not.toBeInTheDocument();
    expect(screen.getByTestId("fleet-summary-idle")).toHaveTextContent("0");
    expect(screen.getByTestId("fleet-summary-stale")).toHaveTextContent("0");

    const agentStream = StubEventSource.instances.find(
      (instance) => !instance.closed,
    );
    act(() => {
      agentStream?.emitNamedEvent(SSE_EVENT_FLEET_UPDATED, {
        agent: { ...beatriz, escalation: makeEscalation() },
      });
    });
    await act(async () => {
      resolveDemoFetch!(Response.json({ agents: [beatriz, carlos] }));
    });
    expect(screen.getByText("Loading live agent fleet")).toBeInTheDocument();
    expect(screen.queryByRole("article")).not.toBeInTheDocument();

    expect(resolveAgentFetch).not.toBeNull();
    await act(async () => {
      resolveAgentFetch!(
        new Response(JSON.stringify({ agents: [beatriz] }), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        }),
      );
      await Promise.resolve();
    });

    expect(
      await screen.findByRole("article", {
        name: "octo-agent-beatriz[bot] on octo/demo",
      }),
    ).toBeInTheDocument();
    expect(
      screen.queryByRole("article", {
        name: "octo-agent-carlos[bot] on octo/demo",
      }),
    ).not.toBeInTheDocument();
    expect(screen.getByTestId("fleet-summary-idle")).toHaveTextContent("1");
    expect(screen.getByTestId("fleet-summary-stale")).toHaveTextContent("0");
    expect(screen.getByRole("article")).toHaveTextContent("Needs attention");
  });

  it("clears fleet cards and counts on same-scope HTTP 404 but retains both on transient errors", async () => {
    vi.useFakeTimers();
    vi.stubGlobal("EventSource", undefined);
    const fleet = { agents: [makeAgent()] };
    let snapshot: FleetAgentsResponse | Response | Error = fleet;
    stubFetch((url) => (url.searchParams.has("repo") ? snapshot : fleet));

    render(
      <MemoryRouter initialEntries={["/?repo=timfpark%2Ffabrica"]}>
        <App />
      </MemoryRouter>,
    );
    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(screen.getByRole("article")).toBeInTheDocument();
    expect(screen.getByTestId("fleet-summary-active")).toHaveTextContent("1");

    for (const error of [
      new Response("{}", { status: 500 }),
      new Error("network down"),
    ]) {
      snapshot = error;
      await act(async () => {
        await vi.advanceTimersByTimeAsync(15_000);
      });
      expect(screen.getByRole("alert")).toHaveTextContent(
        error instanceof Error ? "Unable to reach" : "HTTP 500",
      );
      expect(screen.getByText("Fleet refresh failed")).toBeInTheDocument();
      expect(screen.getByRole("article")).toBeInTheDocument();
      expect(screen.getByTestId("fleet-summary-active")).toHaveTextContent("1");
    }

    snapshot = new Response("{}", { status: 404 });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(15_000);
    });
    expect(screen.queryByRole("article")).not.toBeInTheDocument();
    expect(screen.getByTestId("fleet-summary-active")).toHaveTextContent("0");
    expect(screen.getByRole("alert")).toHaveTextContent(
      "Unable to load live agent fleet",
    );
    expect(screen.getByRole("alert")).toHaveTextContent("HTTP 404");
  });

  it("renders scoped error state on failed scope transition, clears error on next transition, and preserves rows only on same-scope background refresh failure", async () => {
    const alejandro = makeAgent({
      repo: "timfpark/fabrica",
      agent: "octo-agent-alejandro[bot]",
      status: "active",
    });
    const beatriz = makeAgent({
      repo: "octo/demo",
      agent: "octo-agent-beatriz[bot]",
      status: "idle",
      stage: null,
      stage_started_at: null,
      issue_number: null,
      pr_number: null,
    });

    let demoMode: "pending-fail" | "succeed" | "refresh-fail" = "pending-fail";
    let resolveDemoFetch: ((response: Response) => void) | null = null;
    let resolveFabricaFetch: ((response: Response) => void) | null = null;

    stubFetch((url) => {
      const repoParam = url.searchParams.get("repo");
      if (repoParam === "octo/demo") {
        if (demoMode === "pending-fail") {
          return new Promise<Response>((resolve) => {
            resolveDemoFetch = resolve;
          });
        }
        if (demoMode === "succeed") {
          return { agents: [beatriz] };
        }
        return new Response("internal error", { status: 500 });
      }
      if (repoParam === "timfpark/fabrica") {
        return new Promise<Response>((resolve) => {
          resolveFabricaFetch = resolve;
        });
      }
      return { agents: [alejandro, beatriz] };
    });

    render(
      <MemoryRouter initialEntries={["/"]}>
        <App />
        <LocationProbe />
      </MemoryRouter>,
    );

    await screen.findByRole("article", {
      name: "octo-agent-alejandro[bot] on timfpark/fabrica",
    });

    // Switch to octo/demo; emit an interleaved fleet.updated frame on the active stream before the fetch fails
    const globalRepoSelect =
      screen.getByLabelText<HTMLSelectElement>("Repository");
    fireEvent.change(globalRepoSelect, { target: { value: "octo/demo" } });

    await waitFor(() => {
      expect(resolveDemoFetch).not.toBeNull();
    });

    const firstDemoStream = StubEventSource.instances.find(
      (instance) => !instance.closed,
    );
    expect(firstDemoStream).toBeDefined();
    expect(firstDemoStream?.url).toContain("repo=octo%2Fdemo");

    act(() => {
      firstDemoStream?.emitNamedEvent(
        SSE_EVENT_FLEET_UPDATED,
        {
          agent: makeAgent({
            repo: "octo/demo",
            agent: "octo-agent-beatriz[bot]",
            status: "active",
          }),
        },
        "201",
      );
    });

    await act(async () => {
      resolveDemoFetch!(new Response("upstream unavailable", { status: 503 }));
      await Promise.resolve();
    });

    // Scoped error state renders with zero out-of-scope cards or summary counts
    const errorAlert = await screen.findByRole("alert");
    expect(errorAlert).toHaveTextContent("Unable to load live agent fleet");
    expect(errorAlert).toHaveTextContent("HTTP 503");
    expect(screen.queryByText("Fleet refresh failed")).not.toBeInTheDocument();
    expect(
      screen.queryByRole("article", {
        name: "octo-agent-alejandro[bot] on timfpark/fabrica",
      }),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole("article", {
        name: "octo-agent-beatriz[bot] on octo/demo",
      }),
    ).not.toBeInTheDocument();
    expect(screen.getByTestId("fleet-summary-active")).toHaveTextContent("0");
    expect(screen.getByTestId("fleet-summary-idle")).toHaveTextContent("0");

    // Switching to timfpark/fabrica immediately clears previous-scope error and enters loading
    fireEvent.change(globalRepoSelect, {
      target: { value: "timfpark/fabrica" },
    });

    await waitFor(() => {
      expect(screen.getByTestId("location-probe")).toHaveTextContent(
        "/?repo=timfpark%2Ffabrica",
      );
    });

    expect(screen.getByText("Loading live agent fleet")).toBeInTheDocument();
    expect(
      screen.queryByText("Unable to load live agent fleet"),
    ).not.toBeInTheDocument();
    expect(screen.queryByText(/HTTP 503/)).not.toBeInTheDocument();

    expect(resolveFabricaFetch).not.toBeNull();
    await act(async () => {
      resolveFabricaFetch!(
        new Response(JSON.stringify({ agents: [alejandro] }), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        }),
      );
      await Promise.resolve();
    });

    expect(
      await screen.findByRole("article", {
        name: "octo-agent-alejandro[bot] on timfpark/fabrica",
      }),
    ).toBeInTheDocument();

    // Load octo/demo cleanly, then trigger a same-scope background refresh error -> preserves rows
    demoMode = "succeed";
    fireEvent.change(globalRepoSelect, { target: { value: "octo/demo" } });

    expect(
      await screen.findByRole("article", {
        name: "octo-agent-beatriz[bot] on octo/demo",
      }),
    ).toBeInTheDocument();

    const activeDemoStream = StubEventSource.instances.find(
      (instance) => !instance.closed,
    );
    expect(activeDemoStream).toBeDefined();
    expect(activeDemoStream?.url).toContain("repo=octo%2Fdemo");

    demoMode = "refresh-fail";
    act(() => {
      activeDemoStream?.emitNamedEvent(SSE_EVENT_STREAM_RESYNC_REQUIRED, {
        reason: "lagged",
        replay_window: 256,
        last_event_id: 205,
      });
    });

    const refreshAlert = await screen.findByRole("alert");
    expect(refreshAlert).toHaveTextContent("Fleet refresh failed");
    expect(refreshAlert).toHaveTextContent("HTTP 500");
    expect(
      screen.getByRole("article", {
        name: "octo-agent-beatriz[bot] on octo/demo",
      }),
    ).toBeInTheDocument();
    expect(screen.getByTestId("fleet-summary-idle")).toHaveTextContent("1");
  });
});
