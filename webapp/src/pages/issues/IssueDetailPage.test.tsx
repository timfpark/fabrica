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
} from "../../api/stream";
import { App } from "../../App";

type HealthResponse = components["schemas"]["HealthResponse"];
type FleetAgentsResponse = components["schemas"]["FleetAgentsResponse"];
type IssueLifecycleSummary = components["schemas"]["IssueLifecycleSummary"];
type IssueTimelineResponse = components["schemas"]["IssueTimelineResponse"];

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
      { repo: "timfpark/other", last_synced_at: recentIso },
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
    ],
  };
}

function makeSummary(
  overrides: Partial<IssueLifecycleSummary> = {},
): IssueLifecycleSummary {
  return {
    repo: "timfpark/fabrica",
    issue_number: 150,
    issue_trace_id: "trace-timfpark-fabrica-150",
    status: "in_progress",
    owner_agent: "octo-agent-alejandro[bot]",
    pr_number: 210,
    issue_created_at: "2026-12-12T08:00:00Z",
    first_claimed_at: "2026-12-12T08:15:00Z",
    lead_time_ms: 5_400_000,
    cycle_time_ms: 4_500_000,
    pre_claim_triage_wait_ms: 300_000,
    pre_claim_backlog_wait_ms: 600_000,
    active_agent_execution_ms: 2_400_000,
    remote_ci_wait_ms: 900_000,
    peer_review_queue_wait_ms: 600_000,
    human_wait_ms: 600_000,
    unattributed_gap_ms: 0,
    rework_ms: 300_000,
    review_rounds: 2,
    rework_rounds: 1,
    escalation_count: 0,
    total_ai_credits: 4.5,
    total_input_tokens: 120_000,
    total_output_tokens: 30_000,
    updated_at: "2026-12-12T09:30:00Z",
    ...overrides,
  };
}

function makeTimeline(
  overrides: Partial<IssueTimelineResponse> = {},
): IssueTimelineResponse {
  return {
    summary: makeSummary(),
    phase_spans: [
      {
        bucket: "active_agent_execution",
        start_at: "2026-12-12T08:15:00Z",
        end_at: "2026-12-12T08:55:00Z",
        duration_ms: 2_400_000,
      },
    ],
    stage_breakdown: [
      {
        stage: "implementation",
        model: "claude-sonnet-4",
        reasoning_effort: "high",
        context_tier: "long_context",
        invocations: 2,
        total_duration_ms: 1_800_000,
        total_ai_credits: 3.25,
        total_input_tokens: 90_000,
        total_output_tokens: 22_000,
      },
      {
        stage: "review",
        model: "gpt-5.3-codex",
        invocations: 1,
        total_duration_ms: 600_000,
        total_ai_credits: 1.25,
        total_input_tokens: 30_000,
        total_output_tokens: 8_000,
      },
    ],
    entries: [
      {
        ts: "2026-12-12T08:00:00Z",
        source: "git_hub",
        event: "issue.created",
        agent_or_actor: "timfpark",
        details: { labels: ["ready"] },
      },
      {
        ts: "2026-12-12T08:20:00Z",
        source: "runner",
        event: "stage.completed",
        stage: "implementation",
        workflow: "feature_delivery",
        agent_or_actor: "octo-agent-alejandro[bot]",
        pr_number: 210,
        details: { duration_ms: 1_200_000, verdict: "passed" },
      },
      {
        ts: "2026-12-12T09:25:00Z",
        source: "git_hub",
        event: "pr.merged_reconciled",
        agent_or_actor: "timfpark",
        pr_number: 210,
        details: { merged_by: "timfpark" },
      },
    ],
    ...overrides,
  };
}

function stubTimelineFetch(
  handler: (url: URL) => Response | Promise<Response>,
) {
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

      if (parsed.pathname.includes("/timeline")) {
        requestedUrls.push(parsed);
        return Promise.resolve(handler(parsed));
      }

      return Promise.resolve(new Response("{}", { status: 404 }));
    });

  return { spy, requestedUrls };
}

describe("IssueDetailPage (/issues/:issueNumber)", () => {
  beforeEach(() => {
    StubEventSource.instances = [];
    vi.stubGlobal("EventSource", StubEventSource);
  });

  afterEach(() => {
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  it("shows cycle agents and nested local retries without double-counting backward loop spans", async () => {
    const span = makeTimeline().phase_spans[0]!;
    const timeline = makeTimeline({
      phase_spans: [
        {
          ...span,
          pass_kind: "backward_loop",
          stage: "feedback",
          loop_id: "review_feedback",
          loop_cycle: 1,
        },
      ],
      loop_cycles: [
        {
          loop_id: "review_feedback",
          loop_kind: "backward",
          cycle_number: 1,
          trigger_node: "review",
          return_node: "feedback",
          agent: "feedback-agent",
          started_at: span.start_at,
          ended_at: span.end_at,
          wall_clock_ms: span.duration_ms,
          active_duration_ms: span.duration_ms,
        },
        {
          loop_id: "local_check_retry",
          loop_kind: "intra_phase",
          cycle_number: 1,
          trigger_node: "feedback",
          return_node: "feedback",
          agent: "retry-agent",
          started_at: "2026-12-12T08:25:00Z",
          ended_at: "2026-12-12T08:35:00Z",
          wall_clock_ms: 600_000,
          active_duration_ms: 600_000,
        },
      ],
    });
    stubTimelineFetch(() => Response.json(timeline));
    render(
      <MemoryRouter initialEntries={["/issues/150?repo=timfpark%2Ffabrica"]}>
        <App />
      </MemoryRouter>,
    );

    const retry = await screen.findByRole("button", {
      name: /^Intra-phase retry/,
    });
    const inspector = screen.getByTestId("phase-gantt-inspector");
    expect(screen.getByTestId("issue-phase-span-badge")).toHaveTextContent(
      "1 span",
    );
    fireEvent.focus(retry);
    expect(inspector).toHaveTextContent("Stage 5 · Feedback");
    expect(inspector).toHaveTextContent("retry-agent");
    fireEvent.focus(screen.getByTestId("gantt-bar-0"));
    expect(inspector).toHaveTextContent("Review feedback #1");
    expect(inspector).toHaveTextContent("feedback-agent");
  });

  it("renders issue header, validated GitHub links, stage_breakdown, phase timeline slot, and unified runner + GitHub trace", async () => {
    stubTimelineFetch(
      () =>
        new Response(JSON.stringify(makeTimeline()), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        }),
    );

    const { container } = render(
      <MemoryRouter initialEntries={["/issues/150?repo=timfpark%2Ffabrica"]}>
        <App />
      </MemoryRouter>,
    );

    expect(
      screen.getByRole("heading", { name: "Issue #150" }),
    ).toBeInTheDocument();

    // Wait for timeline payload to render.
    expect(
      await screen.findAllByText("trace-timfpark-fabrica-150"),
    ).not.toHaveLength(0);

    // Header links: validated external GitHub issue + PR links and percent-encoded owner link.
    const issueGitHubLink = screen.getByRole("link", {
      name: "timfpark/fabrica#150",
    });
    expect(issueGitHubLink).toHaveAttribute(
      "href",
      "https://github.com/timfpark/fabrica/issues/150",
    );
    expect(issueGitHubLink).toHaveAttribute("target", "_blank");
    expect(issueGitHubLink).toHaveAttribute("rel", "noopener noreferrer");

    const prLink = screen.getByRole("link", { name: "#210" });
    expect(prLink).toHaveAttribute(
      "href",
      "https://github.com/timfpark/fabrica/pull/210",
    );

    const ownerLinks = screen.getAllByRole("link", {
      name: "octo-agent-alejandro[bot]",
    });
    expect(ownerLinks[0]).toHaveAttribute(
      "href",
      "/agents/octo-agent-alejandro%5Bbot%5D?repo=timfpark%2Ffabrica",
    );

    // Phase timeline extension slot reserved for #166.
    expect(screen.getByTestId("issue-phase-timeline-slot")).toBeInTheDocument();

    // Stage breakdown table.
    const stageTable = screen.getByRole("table", {
      name: "Per-stage execution breakdown",
    });
    expect(
      within(stageTable).getByText("Stage 3 · Implementation"),
    ).toBeInTheDocument();
    expect(within(stageTable).getByText("claude-sonnet-4")).toBeInTheDocument();
    expect(within(stageTable).getByText("gpt-5.3-codex")).toBeInTheDocument();
    expect(
      within(stageTable).getByRole("row", {
        name: /claude-sonnet-4 high long_context/,
      }),
    ).toBeInTheDocument();
    expect(
      within(stageTable).getByRole("row", { name: /gpt-5\.3-codex — —/ }),
    ).toBeInTheDocument();

    // Unified event trace renders both Runner and GitHub entries and filters by source.
    expect(screen.getByText("issue.created")).toBeInTheDocument();
    expect(screen.getByText("stage.completed")).toBeInTheDocument();
    expect(screen.getByText("pr.merged_reconciled")).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "GitHub (2)" }));
    expect(screen.getByText("issue.created")).toBeInTheDocument();
    expect(screen.getByText("pr.merged_reconciled")).toBeInTheDocument();
    expect(screen.queryByText("stage.completed")).not.toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "Runner (1)" }));
    expect(screen.getByText("stage.completed")).toBeInTheDocument();
    expect(screen.queryByText("issue.created")).not.toBeInTheDocument();

    // Strict CSP invariant: zero inline styles.
    expect(container.querySelectorAll("[style]")).toHaveLength(0);
  });

  it("handles missing repo query parameter cleanly without calling the timeline API", async () => {
    const { requestedUrls } = stubTimelineFetch(
      () => new Response("{}", { status: 400 }),
    );

    render(
      <MemoryRouter initialEntries={["/issues/150"]}>
        <App />
      </MemoryRouter>,
    );

    expect(screen.getByText("Repository required")).toBeInTheDocument();
    expect(requestedUrls).toHaveLength(0);
  });

  it("handles HTTP 404 responses cleanly with a not-found state", async () => {
    stubTimelineFetch(
      () =>
        new Response(
          JSON.stringify({ code: "not_found", message: "missing" }),
          {
            status: 404,
            headers: { "Content-Type": "application/json" },
          },
        ),
    );

    render(
      <MemoryRouter initialEntries={["/issues/9999?repo=timfpark%2Ffabrica"]}>
        <App />
      </MemoryRouter>,
    );

    expect(
      await screen.findByText("Issue trace not found"),
    ).toBeInTheDocument();
  });

  it("clears previously loaded issue state when switching to a repo/issue returning 404 or error", async () => {
    stubTimelineFetch((url) => {
      const requestedRepo = url.searchParams.get("repo");
      if (requestedRepo === "timfpark/fabrica") {
        return new Response(JSON.stringify(makeTimeline()), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }
      return new Response(
        JSON.stringify({ code: "not_found", message: "missing" }),
        {
          status: 404,
          headers: { "Content-Type": "application/json" },
        },
      );
    });

    render(
      <MemoryRouter initialEntries={["/issues/150?repo=timfpark%2Ffabrica"]}>
        <App />
      </MemoryRouter>,
    );

    // Issue A loads successfully with its summary, stage breakdown, and trace.
    expect(
      await screen.findAllByText("trace-timfpark-fabrica-150"),
    ).not.toHaveLength(0);
    expect(screen.getByText("stage.completed")).toBeInTheDocument();

    // Wait for health response to populate the Repository filter with timfpark/other.
    const repoSelect = screen.getByRole("combobox", { name: "Repository" });
    await waitFor(() => {
      expect(
        within(repoSelect).getByRole("option", { name: "timfpark/other" }),
      ).toBeInTheDocument();
    });

    // Switch Repository filter to timfpark/other where #150 returns 404.
    fireEvent.change(repoSelect, { target: { value: "timfpark/other" } });

    expect(
      await screen.findByText("Issue trace not found"),
    ).toBeInTheDocument();
    expect(
      screen.getByText(
        "No telemetry trace was recorded for timfpark/other#150.",
      ),
    ).toBeInTheDocument();
    expect(
      screen.queryByText("trace-timfpark-fabrica-150"),
    ).not.toBeInTheDocument();
    expect(screen.queryByText("stage.completed")).not.toBeInTheDocument();
    expect(
      screen.queryByRole("table", { name: "Per-stage execution breakdown" }),
    ).not.toBeInTheDocument();
  });

  it("clears previously loaded issue state when switching to a repo/issue returning an HTTP error", async () => {
    stubTimelineFetch((url) => {
      const requestedRepo = url.searchParams.get("repo");
      if (requestedRepo === "timfpark/fabrica") {
        return new Response(JSON.stringify(makeTimeline()), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }
      return new Response(
        JSON.stringify({ code: "internal", message: "boom" }),
        {
          status: 500,
          headers: { "Content-Type": "application/json" },
        },
      );
    });

    render(
      <MemoryRouter initialEntries={["/issues/150?repo=timfpark%2Ffabrica"]}>
        <App />
      </MemoryRouter>,
    );

    expect(
      await screen.findAllByText("trace-timfpark-fabrica-150"),
    ).not.toHaveLength(0);

    const repoSelect = screen.getByRole("combobox", { name: "Repository" });
    await waitFor(() => {
      expect(
        within(repoSelect).getByRole("option", { name: "timfpark/other" }),
      ).toBeInTheDocument();
    });

    fireEvent.change(repoSelect, { target: { value: "timfpark/other" } });

    expect(
      await screen.findByText("Unable to load issue trace"),
    ).toBeInTheDocument();
    expect(
      screen.getByText("Unable to load issue timeline (HTTP 500)"),
    ).toBeInTheDocument();
    expect(
      screen.queryByText("trace-timfpark-fabrica-150"),
    ).not.toBeInTheDocument();
    expect(screen.queryByText("stage.completed")).not.toBeInTheDocument();
  });

  it("refreshes active issue traces on matching lifecycle.updated SSE events and ignores unrelated issues", async () => {
    let callCount = 0;
    const { requestedUrls } = stubTimelineFetch(() => {
      callCount += 1;
      const payload =
        callCount === 1
          ? makeTimeline({
              summary: makeSummary({ status: "in_progress" }),
              entries: [
                {
                  ts: "2026-12-12T08:20:00Z",
                  source: "runner",
                  event: "stage.started",
                  stage: "implementation",
                  agent_or_actor: "octo-agent-alejandro[bot]",
                  details: {},
                },
              ],
            })
          : makeTimeline({
              summary: makeSummary({
                status: "awaiting_review",
                pr_number: 210,
              }),
              phase_spans: [
                {
                  bucket: "active_agent_execution",
                  start_at: "2026-12-12T08:15:00Z",
                  end_at: "2026-12-12T08:45:00Z",
                  duration_ms: 1_800_000,
                },
                {
                  bucket: "peer_review_queue_wait",
                  start_at: "2026-12-12T08:45:00Z",
                  end_at: "2026-12-12T09:00:00Z",
                  duration_ms: 900_000,
                },
              ],
              entries: [
                {
                  ts: "2026-12-12T08:20:00Z",
                  source: "runner",
                  event: "stage.started",
                  stage: "implementation",
                  agent_or_actor: "octo-agent-alejandro[bot]",
                  details: {},
                },
                {
                  ts: "2026-12-12T08:45:00Z",
                  source: "runner",
                  event: "pr.opened",
                  stage: "implementation",
                  agent_or_actor: "octo-agent-alejandro[bot]",
                  pr_number: 210,
                  details: { pr: 210 },
                },
                {
                  ts: "2026-12-12T08:50:00Z",
                  source: "runner",
                  event: "review.claimed",
                  stage: "review",
                  agent_or_actor: "octo-agent-beatriz[bot]",
                  pr_number: 210,
                  details: {},
                },
              ],
            });
      return new Response(JSON.stringify(payload), {
        status: 200,
        headers: { "Content-Type": "application/json" },
      });
    });

    render(
      <MemoryRouter initialEntries={["/issues/150?repo=timfpark%2Ffabrica"]}>
        <App />
      </MemoryRouter>,
    );

    expect(await screen.findByText("stage.started")).toBeInTheDocument();
    expect(requestedUrls).toHaveLength(1);

    await waitFor(() => {
      expect(StubEventSource.instances).toHaveLength(1);
    });

    // Unrelated issue update does not trigger a reload.
    act(() => {
      StubEventSource.instances[0]!.emitNamedEvent(
        SSE_EVENT_LIFECYCLE_UPDATED,
        {
          lifecycle: makeSummary({
            repo: "timfpark/fabrica",
            issue_number: 999,
            status: "merged",
          }),
        },
      );
    });
    expect(requestedUrls).toHaveLength(1);

    // Matching active issue update updates summary and reloads full timeline.
    act(() => {
      StubEventSource.instances[0]!.emitNamedEvent(
        SSE_EVENT_LIFECYCLE_UPDATED,
        {
          lifecycle: makeSummary({
            repo: "timfpark/fabrica",
            issue_number: 150,
            status: "awaiting_review",
          }),
        },
      );
    });

    expect(await screen.findByText("pr.opened")).toBeInTheDocument();
    expect(screen.getByText("Awaiting Review")).toBeInTheDocument();
    expect(requestedUrls).toHaveLength(2);

    // Gantt timeline and companion table refresh cleanly with the new span and agent handoff.
    expect(screen.getByTestId("gantt-bar-1")).toBeInTheDocument();
    expect(screen.getByTestId("phase-gantt-handoffs")).toHaveTextContent(
      "octo-agent-alejandro[bot] → octo-agent-beatriz[bot]",
    );
    const ganttInspector = screen.getByTestId("phase-gantt-inspector");
    fireEvent.click(
      screen.getByRole("button", {
        name: "Inspect span #2: Peer review queue wait",
      }),
    );
    expect(ganttInspector).toHaveTextContent(
      "Span #2 · Peer review queue wait",
    );
  });

  it("renders untrusted timeline strings safely as text nodes with zero inline styles", async () => {
    const xssPayload = '<script>window.__xss=1</script><img src=x onerror="1">';
    stubTimelineFetch(
      () =>
        new Response(
          JSON.stringify(
            makeTimeline({
              summary: makeSummary({
                merged_by: xssPayload,
                merged_at: "2026-12-12T09:30:00Z",
                status: "merged",
              }),
              entries: [
                {
                  ts: "2026-12-12T09:00:00Z",
                  source: "git_hub",
                  event: xssPayload,
                  agent_or_actor: xssPayload,
                  details: { message: xssPayload },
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

    const { container } = render(
      <MemoryRouter initialEntries={["/issues/150?repo=timfpark%2Ffabrica"]}>
        <App />
      </MemoryRouter>,
    );

    expect(await screen.findAllByText(xssPayload)).not.toHaveLength(0);
    expect(container.querySelectorAll("script")).toHaveLength(0);
    expect(container.querySelectorAll("img")).toHaveLength(0);
    expect(container.querySelectorAll("[style]")).toHaveLength(0);
  });

  it("hides minor < 1m unattributed gaps by default in PhaseTimelineSlot and syncs the span badge when toggled", async () => {
    stubTimelineFetch(
      () =>
        new Response(
          JSON.stringify(
            makeTimeline({
              summary: makeSummary({ unattributed_gap_ms: 85_236 }),
              phase_spans: [
                {
                  bucket: "active_agent_execution",
                  stage: "implementation",
                  start_at: "2026-12-12T08:15:00.000Z",
                  end_at: "2026-12-12T08:35:00.000Z",
                  duration_ms: 1_200_000,
                },
                {
                  bucket: "unattributed_gap",
                  start_at: "2026-12-12T08:35:00.000Z",
                  end_at: "2026-12-12T08:35:00.036Z",
                  duration_ms: 36,
                },
                {
                  bucket: "remote_ci_wait",
                  start_at: "2026-12-12T08:35:00.036Z",
                  end_at: "2026-12-12T08:40:00.036Z",
                  duration_ms: 300_000,
                },
                {
                  bucket: "unattributed_gap",
                  start_at: "2026-12-12T08:40:00.036Z",
                  end_at: "2026-12-12T08:40:14.036Z",
                  duration_ms: 14_000,
                },
                {
                  bucket: "unattributed_gap",
                  start_at: "2026-12-12T08:40:14.036Z",
                  end_at: "2026-12-12T08:41:25.236Z",
                  duration_ms: 71_200,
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

    const { container } = render(
      <MemoryRouter initialEntries={["/issues/150?repo=timfpark%2Ffabrica"]}>
        <App />
      </MemoryRouter>,
    );

    const badge = await screen.findByTestId("issue-phase-span-badge");
    expect(badge).toHaveTextContent("3 of 5 spans");

    const table = screen.getByRole("table", { name: "Wall-clock phase spans" });
    expect(within(table).getAllByRole("row")).toHaveLength(4); // 1 header + 3 visible rows

    const legend = screen.getByRole("list", { name: "Phase timeline legend" });
    expect(legend).toHaveTextContent("Unattributed1m 25s");

    const toggle = screen.getByRole("button", {
      name: "Show minor gaps (< 1m)",
    });
    expect(
      screen.getByTestId("phase-gantt-minor-gap-summary"),
    ).toHaveTextContent("2 hidden · 14.0s");

    fireEvent.click(toggle);
    expect(badge).toHaveTextContent("5 spans");
    expect(within(table).getAllByRole("row")).toHaveLength(6); // 1 header + 5 rows
    expect(legend).toHaveTextContent("Unattributed1m 25s");

    fireEvent.click(toggle);
    expect(badge).toHaveTextContent("3 of 5 spans");
    expect(within(table).getAllByRole("row")).toHaveLength(4);
    expect(container.querySelectorAll("[style]")).toHaveLength(0);
  });
});
