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
  SSE_EVENT_TELEMETRY_EVENT,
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
    vi.useRealTimers();
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  it("shows cycle agents and nested local retries without double-counting backward loop spans", async () => {
    const span = makeTimeline().phase_spans[0]!;
    const timeline = makeTimeline({
      summary: makeSummary({
        first_pass_ms: 2_100_000,
        backward_loop_ms: 2_400_000,
        backward_loop_cycles: 1,
        intra_phase_loop_ms: 0,
        intra_phase_loop_cycles: 1,
        loop_breakdown: [
          {
            loop_id: "review_feedback",
            kind: "backward",
            cycles: 1,
            wall_clock_ms: 2_400_000,
          },
          {
            loop_id: "local_check_retry",
            kind: "intra_phase",
            cycles: 1,
            wall_clock_ms: 600_000,
          },
        ],
      }),
      entries: [
        { ts: span.start_at, event: "feedback.started", stage: "feedback" },
        { ts: "2026-12-12T08:24:59.999Z", event: "before", stage: "feedback" },
        {
          ts: "2026-12-12T08:25:00Z",
          event: "retry.started",
          stage: "feedback",
        },
        { ts: "2026-12-12T08:30:00Z", event: "unrelated", stage: "review" },
        { ts: "2026-12-12T08:30:00Z", event: "unstaged" },
        {
          ts: "2026-12-12T08:35:00Z",
          event: "retry.completed",
          stage: "feedback",
        },
        { ts: "2026-12-12T08:35:00.001Z", event: "after", stage: "feedback" },
        { ts: span.end_at, event: "feedback.completed", stage: "feedback" },
      ].map((entry) => ({ ...entry, source: "runner", details: {} })),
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
          trigger_node: "local_checks",
          return_node: "local_checks",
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
    const attribution = screen.getByRole("region", {
      name: "Cycle time attribution",
    });
    expect(attribution).toAppearBefore(retry);
    expect(attribution).toHaveTextContent("First-pass time35m 00s");
    expect(attribution).toHaveTextContent(
      "Backward loop time40m 00s · 53.3% of cycle time · 1 cycle",
    );
    expect(attribution).toHaveTextContent(
      "Intra-phase retry time0ms · 1 retry",
    );
    expect(attribution).toHaveTextContent("Review feedback: 40m 00s");
    expect(attribution).toHaveTextContent("Local check retry: 10m 00s");
    expect(attribution).toHaveTextContent("counted only in the backward loop");
    expect(screen.getByTestId("issue-phase-span-badge")).toHaveTextContent(
      "1 span",
    );
    const matches = () =>
      screen
        .queryAllByText("Timeline match")
        .map((label) => label.closest("li")?.textContent);
    const bar = screen.getByTestId("gantt-bar-0");
    fireEvent.mouseEnter(bar);
    expect(matches()).toHaveLength(6);
    expect(matches()[0]).toContain("feedback.started");
    expect(matches().at(-1)).toContain("feedback.completed");
    fireEvent.mouseLeave(bar);
    expect(matches()).toHaveLength(0);
    fireEvent.focus(retry);
    expect(
      within(inspector).getByText("Stages: Stage 5 · Feedback"),
    ).toBeInTheDocument();
    expect(inspector).toHaveTextContent("retry-agent");
    const retryMatches = [
      expect.stringContaining("retry.started"),
      expect.stringContaining("retry.completed"),
    ];
    expect(matches()).toEqual(retryMatches);
    fireEvent.keyDown(retry, { key: "Enter" });
    fireEvent.blur(retry);
    expect(matches()).toEqual(retryMatches);
    fireEvent.mouseEnter(bar);
    expect(matches()).toHaveLength(6);
    expect(inspector).toHaveTextContent("Review feedback #1");
    expect(inspector).toHaveTextContent("feedback-agent");
    fireEvent.mouseLeave(bar);
    expect(matches()).toEqual(retryMatches);
    fireEvent.click(screen.getByRole("button", { name: "Clear selection" }));
    expect(matches()).toHaveLength(0);
  });

  it("keeps overlapping and repeated PR reclaim observations separate from rework and the Tier 3 gap diagnostic", async () => {
    const claim = (ts: string, details: Record<string, unknown>) => ({
      ts: `2026-12-12T08:${ts}Z`,
      source: "runner" as const,
      event: "work.claimed",
      details: {
        tier: 1,
        target_type: "pr",
        wait_trigger: "ci_completed",
        ...details,
      },
    });
    const timeline = makeTimeline({
      summary: makeSummary({
        first_pass_ms: 3_600_000,
        backward_loop_ms: 900_000,
        backward_loop_cycles: 3,
        intra_phase_loop_ms: 0,
        intra_phase_loop_cycles: 0,
        unattributed_gap_ms: 240_000,
        loop_breakdown: [
          {
            loop_id: "ci_fix",
            kind: "backward",
            cycles: 2,
            wall_clock_ms: 600_000,
          },
          {
            loop_id: "conflict_resolution",
            kind: "backward",
            cycles: 1,
            wall_clock_ms: 300_000,
          },
        ],
      }),
      post_escalation_requeue_ms: 180_000,
      entries: [
        claim("20:00", { queue_wait_ms: 60_000 }),
        claim("20:30", { queue_wait_ms: 90_000 }),
        claim("20:45", {
          wait_trigger: "review_submitted",
          queue_wait_ms: 120_000,
        }),
        claim("21:00", { wait_trigger: "human_unblocked", queue_wait_ms: 0 }),
        claim("22:00", { tier: 2, queue_wait_ms: 999 }),
        claim("23:00", { target_type: "issue", queue_wait_ms: 999 }),
        claim("24:00", {}),
        claim("25:00", { queue_wait_ms: -1 }),
        claim("26:00", { wait_trigger: null, queue_wait_ms: 999 }),
        { ...claim("27:00", { queue_wait_ms: 999 }), source: "git_hub" },
      ],
    });
    stubTimelineFetch(() => Response.json(timeline));
    render(
      <MemoryRouter initialEntries={["/issues/150?repo=timfpark%2Ffabrica"]}>
        <App />
      </MemoryRouter>,
    );

    const delays = await screen.findByRole("region", {
      name: "Agent resumption delays",
    });
    expect(delays).toHaveTextContent("CI completed: 1m 00s, 1m 30s");
    expect(delays).toHaveTextContent("Review submitted: 2m 00s");
    expect(delays).toHaveTextContent("Human unblocked: 0ms");
    expect(delays).not.toHaveTextContent(/999ms|—/);
    expect(delays).toHaveTextContent(
      "Tier 3 post-escalation requeue3m 00s of unattributed gaps",
    );
    expect(delays).toHaveTextContent(
      "not additional time or peer-review queue wait",
    );
    const attribution = screen.getByRole("region", {
      name: "Cycle time attribution",
    });
    expect(attribution).toHaveTextContent(
      "15m 00s · 20.0% of cycle time · 3 cycles",
    );
    expect(attribution).toHaveTextContent("CI repair: 10m 00s (2 cycles)");
    expect(attribution).toHaveTextContent(
      "Conflict resolution: 5m 00s (1 cycle)",
    );
  });

  it("distinguishes zero cycle time from missing reclaim evidence and the default zero requeue diagnostic", async () => {
    stubTimelineFetch(() =>
      Response.json(
        makeTimeline({
          summary: makeSummary({
            cycle_time_ms: 0,
            first_pass_ms: 0,
            backward_loop_ms: 0,
            backward_loop_cycles: 0,
            intra_phase_loop_ms: 0,
            intra_phase_loop_cycles: 0,
          }),
          post_escalation_requeue_ms: 0,
          entries: [
            {
              source: "runner",
              event: "work.claimed",
              ts: "2026-12-12T08:15:00Z",
              details: { tier: 1, target_type: "pr" },
            },
          ],
        }),
      ),
    );
    render(
      <MemoryRouter initialEntries={["/issues/150?repo=timfpark%2Ffabrica"]}>
        <App />
      </MemoryRouter>,
    );
    const attribution = await screen.findByRole("region", {
      name: "Cycle time attribution",
    });
    expect(attribution).toHaveTextContent(
      "0ms · No cycle time elapsed · 0 cycles",
    );
    expect(attribution).not.toHaveTextContent(/NaN|Infinity|%/);
    expect(screen.getAllByText("Not observed")).toHaveLength(2);
  });

  it("distinguishes partial, measured zero, unavailable and legacy stage usage", async () => {
    const timeline = makeTimeline();
    timeline.stage_breakdown[0] = {
      ...timeline.stage_breakdown[0]!,
      measured_ai_credits: 1,
      total_input_tokens: 0,
      measured_input_tokens: 2,
      total_output_tokens: 0,
      measured_output_tokens: 0,
    };
    stubTimelineFetch(() => Response.json(timeline));
    render(
      <MemoryRouter initialEntries={["/issues/150?repo=timfpark%2Ffabrica"]}>
        <App />
      </MemoryRouter>,
    );

    const table = within(
      await screen.findByRole("table", {
        name: "Per-stage execution breakdown",
      }),
    );
    const measured = within(
      table.getByRole("row", { name: /claude-sonnet-4/ }),
    );
    expect(
      measured.getByRole("cell", { name: "3.25 (1/2 measured)" }),
    ).toBeInTheDocument();
    expect(measured.getByRole("cell", { name: "0" })).toBeInTheDocument();
    expect(
      measured.getByRole("cell", { name: "Unavailable" }),
    ).not.toHaveAttribute("title");
    const legacy = within(table.getByRole("row", { name: /gpt-5\.3-codex/ }));
    for (const total of ["1.25", "30.0k", "8.0k"]) {
      expect(
        legacy.getByRole("cell", { name: `${total} (coverage unknown)` }),
      ).toBeInTheDocument();
    }
  });

  it.each([
    {
      followups: {
        discovery_outcome: "measured",
        proposed: 0,
        filed: 0,
        filing_outcome: "not_needed",
        issue_numbers: [],
      },
      expected: "0 proposed · 0 filed",
    },
    {
      followups: {
        discovery_outcome: "skipped_or_failed",
        proposed: null,
        filed: 0,
        filing_outcome: "not_attempted",
      },
      expected: "Check skipped or failed · Filing not attempted",
    },
    {
      followups: {
        discovery_outcome: "measured",
        proposed: 1,
        filed: 0,
        filing_outcome: "failed",
      },
      expected: "1 proposed · 0 filed (filing failed)",
    },
    {
      followups: {
        discovery_outcome: "unknown",
        filed: 2,
        issue_numbers: [31, 32, -1, 0],
      },
      expected: "Proposals unavailable · 2 filed #31 #32",
    },
  ] satisfies {
    followups: components["schemas"]["IssueFollowups"];
    expected: string;
  }[])("shows Stage 7 evidence: $expected", async ({ followups, expected }) => {
    stubTimelineFetch(() =>
      Response.json(
        makeTimeline({
          summary: makeSummary({ status: "closed" }),
          followups,
        }),
      ),
    );
    render(
      <MemoryRouter initialEntries={["/issues/150?repo=timfpark%2Ffabrica"]}>
        <App />
      </MemoryRouter>,
    );
    const summary = await screen.findByRole("region", {
      name: "Issue Summary",
    });
    expect(summary).toHaveTextContent(expected);
    expect(
      within(summary).queryByRole("link", { name: /^#(-1|0)$/ }),
    ).toBeNull();
  });

  it("loads partial filings on post-merge completion and clears child links on a repository change", async () => {
    const timeline = makeTimeline({
      summary: makeSummary({ status: "merged" }),
      followups: { discovery_outcome: "unknown" },
    });
    stubTimelineFetch((url) =>
      url.searchParams.get("repo") === "timfpark/fabrica"
        ? Response.json(timeline)
        : new Response("{}", { status: 404 }),
    );
    render(
      <MemoryRouter initialEntries={["/issues/150?repo=timfpark%2Ffabrica"]}>
        <App />
      </MemoryRouter>,
    );
    expect(
      await screen.findByText("Proposals unavailable · Filings unavailable"),
    ).toBeInTheDocument();
    timeline.followups = {
      discovery_outcome: "measured",
      proposed: 2,
      filed: 1,
      filing_outcome: "partial",
      issue_numbers: [21],
    };
    act(() => {
      StubEventSource.instances[0]!.emitNamedEvent(SSE_EVENT_TELEMETRY_EVENT, {
        seq: 1,
        record: {
          event: "issue.completed",
          repo: "timfpark/fabrica",
          issue_number: 150,
        },
      });
    });
    const child = await screen.findByRole("link", { name: "#21" });
    expect(child).toHaveAttribute(
      "href",
      "https://github.com/timfpark/fabrica/issues/21",
    );
    expect(child).toHaveAttribute("rel", "noopener noreferrer");
    expect(
      screen.getByRole("region", { name: "Issue Summary" }),
    ).toHaveTextContent("2 proposed · 1 filed (partial filing)");

    fireEvent.change(screen.getByRole("combobox", { name: "Repository" }), {
      target: { value: "timfpark/other" },
    });
    expect(child).not.toBeInTheDocument();
    expect(
      await screen.findByText("Issue trace not found"),
    ).toBeInTheDocument();
    expect(screen.queryByText("Stage 7 follow-ups")).not.toBeInTheDocument();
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
    expect(await screen.findByText("Awaiting completion")).toBeInTheDocument();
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
    expect(
      screen.getByText(/Cycle attribution unavailable/),
    ).toBeInTheDocument();
    expect(screen.getAllByText("Not observed")).toHaveLength(2);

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

  it("clears pinned matches and cancels a pending reload when switching repos with identical spans", async () => {
    const { requestedUrls } = stubTimelineFetch((url) => {
      const repo = url.searchParams.get("repo")!;
      return Response.json(
        makeTimeline({
          summary: makeSummary({
            repo,
            issue_trace_id: `${repo}-150`,
            has_runner_telemetry: false,
            first_pass_ms: 0,
            backward_loop_ms: 0,
            intra_phase_loop_ms: 0,
          }),
          post_escalation_requeue_ms: repo === "timfpark/fabrica" ? 30_000 : 0,
        }),
      );
    });
    render(
      <MemoryRouter initialEntries={["/issues/150?repo=timfpark%2Ffabrica"]}>
        <App />
      </MemoryRouter>,
    );
    fireEvent.click(await screen.findByTestId("gantt-bar-0"));
    expect(screen.getByText("Timeline match")).toBeInTheDocument();
    expect(screen.getByText(/30.0s of unattributed gaps/)).toBeInTheDocument();
    act(() => {
      StubEventSource.instances[0]!.emitNamedEvent(
        SSE_EVENT_LIFECYCLE_UPDATED,
        {
          lifecycle: makeSummary({ issue_trace_id: "timfpark/fabrica-150" }),
        },
      );
    });
    fireEvent.change(screen.getByRole("combobox", { name: "Repository" }), {
      target: { value: "timfpark/other" },
    });
    expect(await screen.findAllByText("timfpark/other-150")).not.toHaveLength(
      0,
    );
    expect(screen.getByTestId("gantt-bar-0")).toHaveAttribute(
      "aria-pressed",
      "false",
    );
    expect(screen.queryByText("Timeline match")).not.toBeInTheDocument();
    expect(
      screen.queryByText(/30.0s of unattributed gaps/),
    ).not.toBeInTheDocument();
    expect(
      screen.getByText(/Cycle attribution unavailable/),
    ).toBeInTheDocument();
    act(() => {
      StubEventSource.instances
        .at(-1)!
        .emitNamedEvent(SSE_EVENT_LIFECYCLE_UPDATED, {
          lifecycle: makeSummary({
            repo: "timfpark/other",
            issue_trace_id: "timfpark/other-150",
          }),
        });
    });
    await waitFor(() => expect(requestedUrls).toHaveLength(3));
    expect(requestedUrls.map((url) => url.searchParams.get("repo"))).toEqual([
      "timfpark/fabrica",
      "timfpark/other",
      "timfpark/other",
    ]);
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
    fireEvent.click(screen.getByTestId("gantt-bar-0"));
    expect(screen.getByText("Timeline match")).toBeInTheDocument();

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

    // A burst updates the summary immediately but reloads the timeline only once.
    act(() => {
      StubEventSource.instances[0]!.emitNamedEvent(
        SSE_EVENT_LIFECYCLE_UPDATED,
        { lifecycle: makeSummary() },
      );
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

    expect(requestedUrls).toHaveLength(1);
    expect(screen.getByText("Awaiting Review")).toBeInTheDocument();
    expect(await screen.findByText("pr.opened")).toBeInTheDocument();
    expect(await screen.findAllByText("Timeline match")).toHaveLength(2);
    expect(screen.getByText("stage.started").closest("li")).toHaveTextContent(
      "Timeline match",
    );
    expect(
      screen.getByText("review.claimed").closest("li"),
    ).not.toHaveTextContent("Timeline match");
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
    expect(screen.getAllByText("Timeline match")).toHaveLength(2);
    expect(screen.getByText("review.claimed").closest("li")).toHaveTextContent(
      "Timeline match",
    );
    expect(
      screen.getByText("stage.started").closest("li"),
    ).not.toHaveTextContent("Timeline match");
  });

  it("renders a slow timeline response while one coalesced lifecycle refresh is pending", async () => {
    vi.useFakeTimers();
    let calls = 0;
    const { requestedUrls } = stubTimelineFetch(() => {
      const call = ++calls;
      if (call === 1) {
        return Response.json(makeTimeline());
      }
      const timeline = makeTimeline({
        entries: [
          {
            ts: "2026-12-12T09:30:00Z",
            source: "runner",
            event: call === 2 ? "pr.opened" : "review.claimed",
            details: {},
          },
        ],
      });
      return new Promise<Response>((resolve) => {
        window.setTimeout(() => resolve(Response.json(timeline)), 1_500);
      });
    });
    render(
      <MemoryRouter initialEntries={["/issues/150?repo=timfpark%2Ffabrica"]}>
        <App />
      </MemoryRouter>,
    );
    const advance = async (ms: number) => {
      await act(async () => {
        await vi.advanceTimersByTimeAsync(ms);
      });
    };
    await advance(0);
    expect(screen.getByText("issue.created")).toBeInTheDocument();
    const stream = StubEventSource.instances[0]!;
    for (let frame = 0; frame < 6; frame += 1) {
      act(() => {
        stream.emitNamedEvent(SSE_EVENT_LIFECYCLE_UPDATED, {
          lifecycle: makeSummary(),
        });
      });
      await advance(250);
    }
    expect(requestedUrls).toHaveLength(2);
    await advance(250);
    expect(screen.getByText("pr.opened")).toBeInTheDocument();
    expect(requestedUrls).toHaveLength(3);
    await advance(2_500);
    expect(screen.getByText("review.claimed")).toBeInTheDocument();
    expect(requestedUrls).toHaveLength(3);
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
