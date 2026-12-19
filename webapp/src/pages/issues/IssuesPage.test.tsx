import {
  act,
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "@testing-library/react";
import { MemoryRouter, useLocation, useNavigate } from "react-router";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { components } from "../../api/client";
import {
  EVENT_SOURCE_CLOSED,
  EVENT_SOURCE_CONNECTING,
  EVENT_SOURCE_OPEN,
  SSE_EVENT_LIFECYCLE_UPDATED,
  SSE_EVENT_STREAM_HEARTBEAT,
  SSE_EVENT_STREAM_RESYNC_REQUIRED,
  SSE_EVENT_TELEMETRY_EVENT,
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

function HistoryProbe() {
  const navigate = useNavigate();
  const location = useLocation();
  return (
    <>
      <output data-testid="location">{location.search}</output>
      <button onClick={() => void navigate(-1)}>Go back</button>
    </>
  );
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

  it("defaults /issues to Merged, persists ?status=all for All statuses, resets Clear filters to Merged, and renders effective recency tooltips", async () => {
    const mergedPage: IssuesListResponse = {
      issues: [
        makeIssueSummary({
          repo: "timfpark/fabrica",
          issue_number: 318,
          issue_trace_id: "trace-318",
          status: "merged",
          merged_at: "2026-12-12T08:15:00Z",
          closed_at: "2026-12-12T08:15:00Z",
          updated_at: "2026-12-13T10:00:00Z",
        }),
      ],
      next_cursor: null,
    };
    const allStatusesPage: IssuesListResponse = {
      issues: [
        ...mergedPage.issues,
        makeIssueSummary({
          repo: "timfpark/fabrica",
          issue_number: 319,
          issue_trace_id: "trace-319",
          status: "closed",
          merged_at: null,
          closed_at: "2026-12-11T14:30:00Z",
          updated_at: "2026-12-13T10:00:00Z",
        }),
        makeIssueSummary({
          repo: "timfpark/fabrica",
          issue_number: 320,
          issue_trace_id: "trace-320",
          status: "in_progress",
          merged_at: null,
          closed_at: null,
          updated_at: "2026-12-12T10:00:00Z",
        }),
      ],
      next_cursor: null,
    };

    const { requestedUrls } = stubIssuesFetch((url) => {
      const payload =
        url.searchParams.get("status") === "merged"
          ? mergedPage
          : allStatusesPage;
      return new Response(JSON.stringify(payload), {
        status: 200,
        headers: { "Content-Type": "application/json" },
      });
    });

    render(
      <MemoryRouter initialEntries={["/issues"]}>
        <App />
      </MemoryRouter>,
    );

    const table = await screen.findByRole("table", {
      name: "Tracked issue lifecycles",
    });

    // Absent ?status= defaults to Merged and requests status=merged.
    const statusSelect = screen.getByLabelText("Lifecycle status");
    expect(statusSelect).toHaveValue("merged");
    expect(requestedUrls[0]?.searchParams.get("status")).toBe("merged");
    expect(
      screen.queryByRole("button", { name: "Clear filters" }),
    ).not.toBeInTheDocument();

    // Merged row displays merged_at with "Merged <utc>" tooltip rather than reconciliation updated_at.
    const mergedRow = within(table)
      .getByRole("link", { name: "#318" })
      .closest("tr")!;
    const mergedTime = mergedRow.querySelector("time")!;
    expect(mergedTime).toHaveAttribute("dateTime", "2026-12-12T08:15:00Z");
    expect(mergedTime).toHaveAttribute(
      "title",
      "Merged 2026-12-12 08:15:00 UTC",
    );

    // Selecting All statuses sends no status filter and shows Clear filters.
    fireEvent.change(statusSelect, { target: { value: "all" } });

    const allTable = await screen.findByRole("table", {
      name: "Tracked issue lifecycles",
    });
    await waitFor(() => {
      expect(
        within(allTable).getByRole("link", { name: "#319" }),
      ).toBeInTheDocument();
      expect(
        within(allTable).getByRole("link", { name: "#320" }),
      ).toBeInTheDocument();
    });
    expect(statusSelect).toHaveValue("all");
    expect(
      requestedUrls[requestedUrls.length - 1]?.searchParams.get("status"),
    ).toBeNull();

    // Closed row uses closed_at; active row falls back to updated_at.
    const closedTime = within(allTable)
      .getByRole("link", { name: "#319" })
      .closest("tr")!
      .querySelector("time")!;
    expect(closedTime).toHaveAttribute("dateTime", "2026-12-11T14:30:00Z");
    expect(closedTime).toHaveAttribute(
      "title",
      "Closed 2026-12-11 14:30:00 UTC",
    );

    const activeTime = within(allTable)
      .getByRole("link", { name: "#320" })
      .closest("tr")!
      .querySelector("time")!;
    expect(activeTime).toHaveAttribute("dateTime", "2026-12-12T10:00:00Z");
    expect(activeTime).toHaveAttribute(
      "title",
      "Updated 2026-12-12 10:00:00 UTC",
    );

    // Clear filters resets back to default Merged status.
    fireEvent.click(screen.getByRole("button", { name: "Clear filters" }));

    await waitFor(() => {
      expect(statusSelect).toHaveValue("merged");
      expect(
        requestedUrls[requestedUrls.length - 1]?.searchParams.get("status"),
      ).toBe("merged");
    });
    expect(
      screen.queryByRole("button", { name: "Clear filters" }),
    ).not.toBeInTheDocument();
  });

  it("supports comma-separated multi-status URLs, In Flight dropdown selection, custom multi-status lists, and invalid-token fallback", async () => {
    const inFlightPage: IssuesListResponse = {
      issues: [
        makeIssueSummary({
          repo: "timfpark/fabrica",
          issue_number: 501,
          issue_trace_id: "trace-501",
          status: "in_progress",
        }),
        makeIssueSummary({
          repo: "timfpark/fabrica",
          issue_number: 502,
          issue_trace_id: "trace-502",
          status: "awaiting_review",
        }),
      ],
      next_cursor: null,
    };
    const mergedPage: IssuesListResponse = {
      issues: [
        makeIssueSummary({
          repo: "timfpark/fabrica",
          issue_number: 500,
          issue_trace_id: "trace-500",
          status: "merged",
        }),
      ],
      next_cursor: null,
    };

    const { requestedUrls } = stubIssuesFetch((url) => {
      const status = url.searchParams.get("status");
      const payload =
        status === "in_progress,awaiting_review" ? inFlightPage : mergedPage;
      return new Response(JSON.stringify(payload), {
        status: 200,
        headers: { "Content-Type": "application/json" },
      });
    });

    render(
      <MemoryRouter
        initialEntries={["/issues?status=awaiting_review,in_progress"]}
      >
        <App />
      </MemoryRouter>,
    );

    const table = await screen.findByRole("table", {
      name: "Tracked issue lifecycles",
    });
    expect(
      within(table).getByRole("link", { name: "#501" }),
    ).toBeInTheDocument();
    expect(
      within(table).getByRole("link", { name: "#502" }),
    ).toBeInTheDocument();

    const statusSelect = screen.getByLabelText("Lifecycle status");
    expect(statusSelect).toHaveValue("in_progress,awaiting_review");
    expect(
      within(statusSelect).getByRole("option", { name: "In Flight" }),
    ).toHaveAttribute("value", "in_progress,awaiting_review");
    expect(requestedUrls[0]?.searchParams.get("status")).toBe(
      "in_progress,awaiting_review",
    );
    expect(
      screen.getByRole("button", { name: "Clear filters" }),
    ).toBeInTheDocument();

    // Clear filters resets back to default merged, then selecting In Flight re-applies multi-status.
    fireEvent.click(screen.getByRole("button", { name: "Clear filters" }));
    await waitFor(() => {
      expect(statusSelect).toHaveValue("merged");
      expect(
        requestedUrls[requestedUrls.length - 1]?.searchParams.get("status"),
      ).toBe("merged");
    });

    fireEvent.change(statusSelect, {
      target: { value: "in_progress,awaiting_review" },
    });
    await waitFor(() => {
      expect(statusSelect).toHaveValue("in_progress,awaiting_review");
      expect(
        requestedUrls[requestedUrls.length - 1]?.searchParams.get("status"),
      ).toBe("in_progress,awaiting_review");
    });
  });

  it("renders valid custom multi-status URLs and falls back to merged on invalid or empty comma tokens", async () => {
    const customPage: IssuesListResponse = {
      issues: [
        makeIssueSummary({
          repo: "timfpark/fabrica",
          issue_number: 601,
          issue_trace_id: "trace-601",
          status: "escalated",
        }),
      ],
      next_cursor: null,
    };

    const { requestedUrls } = stubIssuesFetch(() => {
      return new Response(JSON.stringify(customPage), {
        status: 200,
        headers: { "Content-Type": "application/json" },
      });
    });

    const { unmount } = render(
      <MemoryRouter initialEntries={["/issues?status=escalated,open,open"]}>
        <App />
      </MemoryRouter>,
    );

    expect(
      await screen.findByRole("link", { name: "#601" }),
    ).toBeInTheDocument();
    const statusSelect = screen.getByLabelText("Lifecycle status");
    expect(statusSelect).toHaveValue("open,escalated");
    expect(
      within(statusSelect).getByRole("option", { name: "Open, Escalated" }),
    ).toBeInTheDocument();
    expect(requestedUrls[0]?.searchParams.get("status")).toBe("open,escalated");

    unmount();

    // Invalid/empty tokens fall back safely to default `merged`.
    render(
      <MemoryRouter initialEntries={["/issues?status=in_progress,bogus"]}>
        <App />
      </MemoryRouter>,
    );

    expect(
      await screen.findByRole("link", { name: "#601" }),
    ).toBeInTheDocument();
    expect(screen.getByLabelText("Lifecycle status")).toHaveValue("merged");
    expect(
      requestedUrls[requestedUrls.length - 1]?.searchParams.get("status"),
    ).toBe("merged");
  });

  it("honors explicit ?status=all on initial mount without snapping back to merged", async () => {
    const { requestedUrls } = stubIssuesFetch(() => {
      const payload: IssuesListResponse = {
        issues: [
          makeIssueSummary({
            repo: "timfpark/fabrica",
            issue_number: 401,
            status: "open",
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
      <MemoryRouter initialEntries={["/issues?status=all"]}>
        <App />
      </MemoryRouter>,
    );

    expect(
      await screen.findByRole("link", { name: "#401" }),
    ).toBeInTheDocument();
    expect(screen.getByLabelText("Lifecycle status")).toHaveValue("all");
    expect(requestedUrls[0]?.searchParams.get("status")).toBeNull();
    expect(
      screen.getByRole("button", { name: "Clear filters" }),
    ).toBeInTheDocument();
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

    // Clearing local filters resets status back to default (`merged`) and removes `role`.
    fireEvent.click(screen.getByRole("button", { name: "Clear filters" }));

    await waitFor(() => {
      const last = requestedUrls[requestedUrls.length - 1];
      expect(last?.searchParams.get("status")).toBe("merged");
      expect(last?.searchParams.get("role")).toBeNull();
    });
  });

  it("shares outstanding scope across pages, history and reset without leaking cursors on failure", async () => {
    const { requestedUrls } = stubIssuesFetch(({ searchParams }) => {
      if (!searchParams.has("escalation")) {
        return new Response("{}", { status: 500 });
      }
      const more = searchParams.has("cursor");
      return Response.json({
        issues: [
          makeIssueSummary({
            repo: "octo/demo",
            issue_number: more ? 152 : 151,
            issue_trace_id: more ? "trace-152" : "trace-151",
          }),
        ],
        next_cursor: more ? null : "outstanding-page-2",
      });
    });
    render(
      <MemoryRouter
        initialEntries={[
          "/issues?repo=octo%2Fdemo&role=reviewer&status=in_progress",
        ]}
      >
        <App />
        <HistoryProbe />
      </MemoryRouter>,
    );
    await screen.findByText("Unable to load issues");
    const filter = screen.getByRole("combobox", { name: "Escalation" });
    fireEvent.change(filter, { target: { value: "outstanding" } });
    await screen.findByText("#151");
    expect(screen.getByTestId("location")).toHaveTextContent(
      "escalation=outstanding",
    );
    fireEvent.click(screen.getByRole("button", { name: "Load more issues" }));
    await screen.findByText("#152");
    const more = requestedUrls.at(-1)!.searchParams;
    expect(more.get("escalation")).toBe("outstanding");
    expect(more.get("status")).toBe("in_progress");
    expect(more.get("role")).toBe("reviewer");
    expect(more.get("repo")).toBe("octo/demo");
    expect(more.get("cursor")).toBe("outstanding-page-2");
    fireEvent.click(screen.getByText("Go back"));
    await screen.findByText("Unable to load issues");
    expect(screen.queryByText("#152")).not.toBeInTheDocument();
    expect(requestedUrls.at(-1)!.searchParams.has("cursor")).toBe(false);
    expect(filter).toHaveValue("");
    fireEvent.change(filter, { target: { value: "outstanding" } });
    await screen.findByText("#151");
    fireEvent.click(screen.getByRole("button", { name: "Clear filters" }));
    await screen.findByText("Unable to load issues");
    expect(screen.getByTestId("location").textContent).toBe(
      "?repo=octo%2Fdemo",
    );
    expect(screen.queryByText("#151")).not.toBeInTheDocument();
    expect(screen.queryByText("Load more issues")).not.toBeInTheDocument();
    expect(requestedUrls.at(-1)!.searchParams.get("status")).toBe("merged");
  });

  it("loads an outstanding bookmark across statuses and refreshes membership on work events and reconnect", async () => {
    let issues: IssueLifecycleSummary[] = [];
    const { requestedUrls } = stubIssuesFetch(() => Response.json({ issues }));
    render(
      <MemoryRouter
        initialEntries={[
          "/issues?repo=octo%2Fdemo&agent=peer&escalation=outstanding",
        ]}
      >
        <App />
      </MemoryRouter>,
    );
    await screen.findByText("No issues match this scope");
    expect(screen.getByLabelText("Escalation")).toHaveValue("outstanding");
    expect(screen.getByLabelText("Lifecycle status")).toHaveValue("all");
    expect(requestedUrls[0]!.searchParams.has("status")).toBe(false);
    expect(requestedUrls[0]!.searchParams.get("agent")).toBe("peer");
    await waitFor(() => expect(StubEventSource.instances).toHaveLength(1));
    const stream = StubEventSource.instances[0]!;
    expect(stream.url).not.toContain("agent=");
    const issue = makeIssueSummary({
      repo: "octo/demo",
      owner_agent: "replacement",
    });
    issues = [issue];
    act(() => {
      stream.emitNamedEvent(SSE_EVENT_TELEMETRY_EVENT, {
        seq: 1,
        record: {
          repo: issue.repo,
          event: "escalation.triggered",
          agent: "original",
        },
      });
    });
    await screen.findByText("#150");
    issues = [];
    act(() =>
      stream.emitNamedEvent(SSE_EVENT_LIFECYCLE_UPDATED, { lifecycle: issue }),
    );
    await screen.findByText("No issues match this scope");
    issues = [issue];
    act(() =>
      stream.emitNamedEvent(SSE_EVENT_STREAM_RESYNC_REQUIRED, {
        reason: "projection_topic_reconnect",
        replay_window: 1000,
      }),
    );
    await screen.findByText("#150");
    expect(
      requestedUrls.every(
        (url) => url.searchParams.get("escalation") === "outstanding",
      ),
    ).toBe(true);
  });

  it("applies outstanding snapshots during sustained SSE and drops queued work on scope change", async () => {
    vi.useFakeTimers();
    const responses: Array<(response: Response) => void> = [];
    const { requestedUrls } = stubIssuesFetch(
      () => new Promise<Response>((resolve) => responses.push(resolve)),
    );
    const complete = async (
      index: number,
      issueNumber: number,
      cursor: string | null = null,
    ) => {
      await act(async () => {
        responses[index]!(
          Response.json({
            issues: [makeIssueSummary({ issue_number: issueNumber })],
            next_cursor: cursor,
          }),
        );
        await vi.advanceTimersByTimeAsync(0);
      });
    };

    render(
      <MemoryRouter initialEntries={["/issues?escalation=outstanding"]}>
        <App />
      </MemoryRouter>,
    );
    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });
    const stream = StubEventSource.instances[0]!;
    const emitBurst = async () => {
      await act(async () => {
        for (let i = 0; i < 6; i += 1) {
          stream.emitNamedEvent(SSE_EVENT_LIFECYCLE_UPDATED, {
            lifecycle: makeIssueSummary(),
          });
          await vi.advanceTimersByTimeAsync(100);
        }
      });
    };

    await emitBurst();
    expect(requestedUrls).toHaveLength(1);
    await complete(0, 151);
    expect(screen.getByText("#151")).toBeInTheDocument();
    expect(requestedUrls).toHaveLength(2);
    expect(requestedUrls[1]!.searchParams.get("to")).toBe(
      new Date().toISOString(),
    );

    await act(async () => {
      stream.emitNamedEvent(SSE_EVENT_STREAM_RESYNC_REQUIRED, {
        reason: "projection_topic_reconnect",
        replay_window: 1000,
      });
      await vi.advanceTimersByTimeAsync(0);
    });
    await emitBurst();
    expect(requestedUrls).toHaveLength(2);
    await complete(1, 152, "old-scope-cursor");
    expect(screen.getByText("#152")).toBeInTheDocument();
    expect(requestedUrls).toHaveLength(3);
    expect(screen.getByText("Load more issues")).toBeInTheDocument();

    await emitBurst();
    fireEvent.change(screen.getByLabelText("Agent role"), {
      target: { value: "reviewer" },
    });
    expect(screen.queryByText("#152")).not.toBeInTheDocument();
    expect(screen.queryByText("Load more issues")).not.toBeInTheDocument();
    expect(requestedUrls).toHaveLength(4);
    expect(requestedUrls[3]!.searchParams.get("role")).toBe("reviewer");
    expect(requestedUrls[3]!.searchParams.has("cursor")).toBe(false);
    await complete(3, 154);
    await complete(2, 153, "stale-cursor");
    await act(async () => {
      await vi.advanceTimersByTimeAsync(250);
    });
    expect(screen.getByText("#154")).toBeInTheDocument();
    expect(screen.queryByText("#153")).not.toBeInTheDocument();
    expect(screen.queryByText("Load more issues")).not.toBeInTheDocument();
    expect(requestedUrls).toHaveLength(4);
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

    const issueRow = within(table)
      .getByRole("link", { name: "#150" })
      .closest("tr")!;
    expect(await within(issueRow).findByText("Merged")).toBeInTheDocument();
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

  it("clears previous rows and nextCursor when switching status, repo, or agent fails with HTTP 500 or 404", async () => {
    const initialPage: IssuesListResponse = {
      issues: [
        makeIssueSummary({
          repo: "timfpark/fabrica",
          issue_number: 150,
          issue_trace_id: "trace-initial-150",
          status: "in_progress",
        }),
      ],
      next_cursor: "cursor-initial-2",
    };

    stubIssuesFetch((url) => {
      if (url.searchParams.get("status") === "closed") {
        return new Response(JSON.stringify({ message: "boom" }), {
          status: 500,
          headers: { "Content-Type": "application/json" },
        });
      }
      if (url.searchParams.get("repo") === "octo/demo") {
        return new Response(JSON.stringify({ message: "not found" }), {
          status: 404,
          headers: { "Content-Type": "application/json" },
        });
      }
      if (url.searchParams.get("agent") === "octo-agent-beatriz[bot]") {
        return new Response(JSON.stringify({ message: "agent error" }), {
          status: 500,
          headers: { "Content-Type": "application/json" },
        });
      }
      return new Response(JSON.stringify(initialPage), {
        status: 200,
        headers: { "Content-Type": "application/json" },
      });
    });

    render(
      <MemoryRouter initialEntries={["/issues"]}>
        <App />
      </MemoryRouter>,
    );

    expect(
      await screen.findByRole("link", { name: "#150" }),
    ).toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: "Load more issues" }),
    ).toBeInTheDocument();

    // Switching status to a failing scope clears stale rows and pagination cursor.
    fireEvent.change(screen.getByLabelText("Lifecycle status"), {
      target: { value: "closed" },
    });

    expect(
      await screen.findByText("Unable to load issues"),
    ).toBeInTheDocument();
    expect(
      screen.getByText("Unable to load issues (HTTP 500)"),
    ).toBeInTheDocument();
    expect(screen.queryByText("Issues refresh failed")).not.toBeInTheDocument();
    expect(
      screen.queryByRole("link", { name: "#150" }),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "Load more issues" }),
    ).not.toBeInTheDocument();

    // Reset status so initial rows and cursor load again before testing repo switch.
    fireEvent.change(screen.getByLabelText("Lifecycle status"), {
      target: { value: "merged" },
    });
    expect(
      await screen.findByRole("link", { name: "#150" }),
    ).toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: "Load more issues" }),
    ).toBeInTheDocument();

    const repoSelect = screen.getByRole("combobox", { name: "Repository" });
    await waitFor(() => {
      expect(
        within(repoSelect).getByRole("option", { name: "octo/demo" }),
      ).toBeInTheDocument();
    });
    fireEvent.change(repoSelect, { target: { value: "octo/demo" } });

    expect(
      await screen.findByText("Unable to load issues"),
    ).toBeInTheDocument();
    expect(
      screen.getByText("Unable to load issues (HTTP 404)"),
    ).toBeInTheDocument();
    expect(screen.queryByText("Issues refresh failed")).not.toBeInTheDocument();
    expect(
      screen.queryByRole("link", { name: "#150" }),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "Load more issues" }),
    ).not.toBeInTheDocument();

    // Reset repo and test agent switch failing with HTTP 500.
    fireEvent.change(repoSelect, { target: { value: "" } });
    expect(
      await screen.findByRole("link", { name: "#150" }),
    ).toBeInTheDocument();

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
      await screen.findByText("Unable to load issues"),
    ).toBeInTheDocument();
    expect(
      screen.getByText("Unable to load issues (HTTP 500)"),
    ).toBeInTheDocument();
    expect(
      screen.queryByRole("link", { name: "#150" }),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "Load more issues" }),
    ).not.toBeInTheDocument();
  });

  it("clears stale rows, nextCursor, and loadMoreError during pending role switch and discards stale in-flight load-more", async () => {
    let loadMoreAttempts = 0;
    let resolveStaleLoadMore: ((response: Response) => void) | null = null;
    let resolveReviewerScope: ((response: Response) => void) | null = null;

    const initialPage: IssuesListResponse = {
      issues: [
        makeIssueSummary({
          repo: "timfpark/fabrica",
          issue_number: 150,
          issue_trace_id: "trace-any-150",
        }),
      ],
      next_cursor: "cursor-any-2",
    };

    const stalePage2: IssuesListResponse = {
      issues: [
        makeIssueSummary({
          repo: "timfpark/fabrica",
          issue_number: 999,
          issue_trace_id: "trace-stale-999",
        }),
      ],
      next_cursor: "cursor-stale-3",
    };

    const reviewerPage: IssuesListResponse = {
      issues: [
        makeIssueSummary({
          repo: "octo/demo",
          issue_number: 201,
          issue_trace_id: "trace-reviewer-201",
        }),
      ],
      next_cursor: null,
    };

    stubIssuesFetch((url) => {
      if (url.searchParams.get("role") === "reviewer") {
        return new Promise<Response>((resolve) => {
          resolveReviewerScope = resolve;
        });
      }
      if (url.searchParams.get("cursor") === "cursor-any-2") {
        loadMoreAttempts += 1;
        if (loadMoreAttempts === 1) {
          return new Response(JSON.stringify({ message: "transient" }), {
            status: 503,
            headers: { "Content-Type": "application/json" },
          });
        }
        return new Promise<Response>((resolve) => {
          resolveStaleLoadMore = resolve;
        });
      }
      return new Response(JSON.stringify(initialPage), {
        status: 200,
        headers: { "Content-Type": "application/json" },
      });
    });

    render(
      <MemoryRouter initialEntries={["/issues"]}>
        <App />
      </MemoryRouter>,
    );

    expect(
      await screen.findByRole("link", { name: "#150" }),
    ).toBeInTheDocument();

    // First load-more fails to populate loadMoreError; retry leaves a stale load-more in flight.
    fireEvent.click(screen.getByRole("button", { name: "Load more issues" }));
    expect(
      await screen.findByText("Unable to load more issues"),
    ).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "Retry" }));
    expect(
      screen.getByRole("button", { name: "Loading more issues…" }),
    ).toBeDisabled();

    // Switch role scope while both the old load-more and new scope fetch remain pending.
    fireEvent.change(screen.getByLabelText("Agent role"), {
      target: { value: "reviewer" },
    });

    expect(screen.getByText("Loading issues")).toBeInTheDocument();
    expect(
      screen.queryByRole("link", { name: "#150" }),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: /load(ing)? more issues/i }),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByText("Unable to load more issues"),
    ).not.toBeInTheDocument();

    // Resolving the stale load-more from the prior scope must not leak rows or clear loading.
    expect(resolveStaleLoadMore).not.toBeNull();
    await act(async () => {
      resolveStaleLoadMore!(
        new Response(JSON.stringify(stalePage2), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        }),
      );
      await Promise.resolve();
    });

    expect(screen.getByText("Loading issues")).toBeInTheDocument();
    expect(
      screen.queryByRole("link", { name: "#999" }),
    ).not.toBeInTheDocument();

    // Resolving the active scope renders only the new scope's issues and cursor.
    expect(resolveReviewerScope).not.toBeNull();
    await act(async () => {
      resolveReviewerScope!(
        new Response(JSON.stringify(reviewerPage), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        }),
      );
      await Promise.resolve();
    });

    expect(
      await screen.findByRole("link", { name: "#201" }),
    ).toBeInTheDocument();
    expect(
      screen.queryByRole("link", { name: "#150" }),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole("link", { name: "#999" }),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "Load more issues" }),
    ).not.toBeInTheDocument();
  });

  it.each(["poll", "pagination"])(
    "retains issues on network failure but clears rows and cursor on same-scope %s HTTP 404",
    async (request) => {
      vi.useFakeTimers();
      vi.stubGlobal("EventSource", undefined);
      const page: IssuesListResponse = {
        issues: [makeIssueSummary()],
        next_cursor: "cursor-2",
      };
      stubIssuesFetch(
        vi
          .fn<() => Promise<Response>>()
          .mockResolvedValueOnce(Response.json(page))
          .mockRejectedValueOnce(new TypeError("offline"))
          .mockResolvedValueOnce(Response.json({}, { status: 404 })),
      );

      render(
        <MemoryRouter initialEntries={["/issues"]}>
          <App />
        </MemoryRouter>,
      );
      await act(async () => {
        await vi.advanceTimersByTimeAsync(60_000);
      });
      expect(screen.getByText("Issues refresh failed")).toBeInTheDocument();
      expect(screen.getByRole("link", { name: "#150" })).toBeInTheDocument();
      const more = screen.getByRole("button", { name: "Load more issues" });
      expect(more).toBeEnabled();

      await act(async () => {
        if (request === "pagination") {
          fireEvent.click(more);
        } else {
          await vi.advanceTimersByTimeAsync(60_000);
        }
      });
      expect(screen.getByRole("alert")).toHaveTextContent("HTTP 404");
      expect(
        screen.queryByText("Issues refresh failed"),
      ).not.toBeInTheDocument();
      expect(
        screen.queryByRole("link", { name: "#150" }),
      ).not.toBeInTheDocument();
      expect(
        screen.queryByRole("button", { name: "Load more issues" }),
      ).not.toBeInTheDocument();
    },
  );

  it("preserves rows under refresh banner on same-scope failure, then clears them on failing time-window switch and recovers on Retry", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-12-13T10:00:00.000Z"));
    vi.stubGlobal("EventSource", undefined);

    let defaultWindowAttempts = 0;
    let sevenDayAttempts = 0;

    stubIssuesFetch((url) => {
      const from = url.searchParams.get("from");
      const isSevenDay = from === "2026-12-06T10:01:00.000Z";

      if (isSevenDay) {
        sevenDayAttempts += 1;
        if (sevenDayAttempts === 1) {
          return new Response(JSON.stringify({ message: "window error" }), {
            status: 500,
            headers: { "Content-Type": "application/json" },
          });
        }
        const recovered: IssuesListResponse = {
          issues: [
            makeIssueSummary({
              issue_number: 202,
              issue_trace_id: "trace-7d-202",
            }),
          ],
          next_cursor: null,
        };
        return new Response(JSON.stringify(recovered), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }

      defaultWindowAttempts += 1;
      if (defaultWindowAttempts === 2) {
        return new Response(JSON.stringify({ message: "transient" }), {
          status: 503,
          headers: { "Content-Type": "application/json" },
        });
      }
      const initial: IssuesListResponse = {
        issues: [
          makeIssueSummary({
            issue_number: 150,
            issue_trace_id: "trace-24h-150",
          }),
        ],
        next_cursor: "cursor-24h-2",
      };
      return new Response(JSON.stringify(initial), {
        status: 200,
        headers: { "Content-Type": "application/json" },
      });
    });

    render(
      <MemoryRouter initialEntries={["/issues"]}>
        <App />
      </MemoryRouter>,
    );

    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(screen.getByRole("link", { name: "#150" })).toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: "Load more issues" }),
    ).toBeInTheDocument();

    // Same-scope poll refresh fails -> keep existing rows and cursor under refresh error banner.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(60_000);
    });
    expect(screen.getByText("Issues refresh failed")).toBeInTheDocument();
    expect(
      screen.getByText("Unable to load issues (HTTP 503)"),
    ).toBeInTheDocument();
    expect(screen.getByRole("link", { name: "#150" })).toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: "Load more issues" }),
    ).toBeInTheDocument();

    // Switching to 7d time window fails -> clear stale rows and cursor, show full error state.
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "7d" }));
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(screen.getByText("Unable to load issues")).toBeInTheDocument();
    expect(
      screen.getByText("Unable to load issues (HTTP 500)"),
    ).toBeInTheDocument();
    expect(screen.queryByText("Issues refresh failed")).not.toBeInTheDocument();
    expect(
      screen.queryByRole("link", { name: "#150" }),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "Load more issues" }),
    ).not.toBeInTheDocument();

    // Retry recovers cleanly for the 7d scope.
    await act(async () => {
      fireEvent.click(
        within(screen.getByRole("alert")).getByRole("button", {
          name: "Retry",
        }),
      );
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(screen.getByRole("link", { name: "#202" })).toBeInTheDocument();
    expect(screen.queryByText("Unable to load issues")).not.toBeInTheDocument();
  });

  it("discards stale Load more issues response when an in-flight same-scope poll refresh commits first", async () => {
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

    stubIssuesFetch((url) => {
      const cursor = url.searchParams.get("cursor");
      calls.push({
        from: url.searchParams.get("from"),
        to: url.searchParams.get("to"),
        cursor,
      });

      if (cursor === null) {
        snapshotRequests += 1;
        if (snapshotRequests === 1) {
          const snapshot1: IssuesListResponse = {
            issues: [
              makeIssueSummary({
                issue_number: 101,
                issue_trace_id: "trace-snap1-101",
              }),
            ],
            next_cursor: "cursor-snap-1",
          };
          return new Response(JSON.stringify(snapshot1), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          });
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

      const snapshot2Page2: IssuesListResponse = {
        issues: [
          makeIssueSummary({
            issue_number: 200,
            issue_trace_id: "trace-snap2-200",
          }),
        ],
        next_cursor: null,
      };
      return new Response(JSON.stringify(snapshot2Page2), {
        status: 200,
        headers: { "Content-Type": "application/json" },
      });
    });

    render(
      <MemoryRouter initialEntries={["/issues"]}>
        <App />
      </MemoryRouter>,
    );

    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(screen.getByRole("link", { name: "#101" })).toBeInTheDocument();

    // Trigger same-scope background poll; leave it in flight.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(60_000);
    });
    expect(resolvePollRefresh).not.toBeNull();
    expect(calls[1]).toEqual({
      from: "2026-12-12T10:01:00.000Z",
      to: "2026-12-13T10:01:00.000Z",
      cursor: null,
    });

    // Click Load more issues while poll is still in flight -> uses snapshot 1 bounds and cursor.
    fireEvent.click(screen.getByRole("button", { name: "Load more issues" }));
    expect(resolveStaleLoadMore).not.toBeNull();
    expect(
      screen.getByRole("button", { name: "Loading more issues…" }),
    ).toBeDisabled();
    expect(calls[2]).toEqual({
      from: "2026-12-12T10:00:00.000Z",
      to: "2026-12-13T10:00:00.000Z",
      cursor: "cursor-snap-1",
    });

    // Background poll commits first with snapshot 2 bounds and cursor.
    await act(async () => {
      const snapshot2: IssuesListResponse = {
        issues: [
          makeIssueSummary({
            issue_number: 201,
            issue_trace_id: "trace-snap2-201",
          }),
        ],
        next_cursor: "cursor-snap-2",
      };
      resolvePollRefresh!(
        new Response(JSON.stringify(snapshot2), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        }),
      );
      await Promise.resolve();
    });

    expect(screen.getByRole("link", { name: "#201" })).toBeInTheDocument();
    expect(
      screen.queryByRole("link", { name: "#101" }),
    ).not.toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: "Load more issues" }),
    ).toBeEnabled();

    // Stale Load more issues resolves next -> must be discarded without corrupting rows or nextCursor.
    await act(async () => {
      const stalePage2: IssuesListResponse = {
        issues: [
          makeIssueSummary({
            issue_number: 100,
            issue_trace_id: "trace-stale-100",
          }),
        ],
        next_cursor: "cursor-snap-1-next",
      };
      resolveStaleLoadMore!(
        new Response(JSON.stringify(stalePage2), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        }),
      );
      await Promise.resolve();
    });

    expect(
      screen.queryByRole("link", { name: "#100" }),
    ).not.toBeInTheDocument();
    expect(screen.getByRole("link", { name: "#201" })).toBeInTheDocument();

    // Next pagination click must pair snapshot 2 bounds with cursor-snap-2 (not cursor-snap-1-next).
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Load more issues" }));
      await vi.advanceTimersByTimeAsync(0);
    });

    expect(calls[3]).toEqual({
      from: "2026-12-12T10:01:00.000Z",
      to: "2026-12-13T10:01:00.000Z",
      cursor: "cursor-snap-2",
    });
    expect(screen.getByRole("link", { name: "#200" })).toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "Load more issues" }),
    ).not.toBeInTheDocument();
  });

  it("completes Load more issues against surviving snapshot when an in-flight same-scope poll refresh fails first", async () => {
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

    stubIssuesFetch((url) => {
      const cursor = url.searchParams.get("cursor");
      calls.push({
        from: url.searchParams.get("from"),
        to: url.searchParams.get("to"),
        cursor,
      });

      if (cursor === null) {
        snapshotRequests += 1;
        if (snapshotRequests === 1) {
          const snapshot1: IssuesListResponse = {
            issues: [
              makeIssueSummary({
                issue_number: 101,
                issue_trace_id: "trace-snap1-101",
              }),
            ],
            next_cursor: "cursor-snap-1",
          };
          return new Response(JSON.stringify(snapshot1), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          });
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

      const snapshot1Page3: IssuesListResponse = {
        issues: [
          makeIssueSummary({
            issue_number: 99,
            issue_trace_id: "trace-snap1-99",
          }),
        ],
        next_cursor: null,
      };
      return new Response(JSON.stringify(snapshot1Page3), {
        status: 200,
        headers: { "Content-Type": "application/json" },
      });
    });

    render(
      <MemoryRouter initialEntries={["/issues"]}>
        <App />
      </MemoryRouter>,
    );

    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(screen.getByRole("link", { name: "#101" })).toBeInTheDocument();

    // Start background poll and leave it in flight.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(60_000);
    });
    expect(resolvePollRefresh).not.toBeNull();

    // Start Load more issues against snapshot 1 while poll is in flight.
    fireEvent.click(screen.getByRole("button", { name: "Load more issues" }));
    expect(resolveLoadMore).not.toBeNull();

    // Background poll fails first -> applied snapshot generation must NOT advance.
    await act(async () => {
      resolvePollRefresh!(
        new Response(JSON.stringify({ message: "transient" }), {
          status: 503,
          headers: { "Content-Type": "application/json" },
        }),
      );
      await Promise.resolve();
    });

    expect(screen.getByText("Issues refresh failed")).toBeInTheDocument();
    expect(screen.getByRole("link", { name: "#101" })).toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: "Loading more issues…" }),
    ).toBeDisabled();

    // Load more issues resolves -> appends page 2 onto surviving snapshot 1.
    await act(async () => {
      const snapshot1Page2: IssuesListResponse = {
        issues: [
          makeIssueSummary({
            issue_number: 100,
            issue_trace_id: "trace-snap1-100",
          }),
        ],
        next_cursor: "cursor-snap-1-next",
      };
      resolveLoadMore!(
        new Response(JSON.stringify(snapshot1Page2), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        }),
      );
      await Promise.resolve();
    });

    expect(screen.getByRole("link", { name: "#100" })).toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: "Load more issues" }),
    ).toBeEnabled();

    // Next pagination click stays pinned to snapshot 1 bounds with cursor-snap-1-next.
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Load more issues" }));
      await vi.advanceTimersByTimeAsync(0);
    });

    expect(calls[3]).toEqual({
      from: "2026-12-12T10:00:00.000Z",
      to: "2026-12-13T10:00:00.000Z",
      cursor: "cursor-snap-1-next",
    });
    expect(screen.getByRole("link", { name: "#99" })).toBeInTheDocument();
  });

  it("explains the active Merged filter on empty default /issues and offers a one-click Show all statuses action", async () => {
    const activeIssuesPage: IssuesListResponse = {
      issues: [
        makeIssueSummary({
          repo: "timfpark/fabrica",
          issue_number: 329,
          issue_trace_id: "trace-329",
          status: "in_progress",
        }),
      ],
      next_cursor: null,
    };
    const emptyPage: IssuesListResponse = {
      issues: [],
      next_cursor: null,
    };

    const { requestedUrls } = stubIssuesFetch((url) => {
      const payload =
        url.searchParams.get("status") === null &&
        url.searchParams.get("repo") === null
          ? activeIssuesPage
          : emptyPage;
      return new Response(JSON.stringify(payload), {
        status: 200,
        headers: { "Content-Type": "application/json" },
      });
    });

    const { unmount } = render(
      <MemoryRouter initialEntries={["/issues"]}>
        <App />
      </MemoryRouter>,
    );

    expect(
      await screen.findByText("No issues match this scope"),
    ).toBeInTheDocument();
    expect(
      screen.getByText(
        "No Merged issues were found in the selected time window (Status filter: Merged). Switch Status to All statuses to view all tracked issues, or widen the time window.",
      ),
    ).toBeInTheDocument();
    expect(
      screen.queryByText(
        "No tracked issue lifecycles have been recorded in the selected time window.",
      ),
    ).not.toBeInTheDocument();

    const showAllButton = screen.getByRole("button", {
      name: "Show all statuses",
    });
    fireEvent.click(showAllButton);

    expect(
      await screen.findByRole("link", { name: "#329" }),
    ).toBeInTheDocument();
    expect(screen.getByLabelText("Lifecycle status")).toHaveValue("all");
    expect(
      requestedUrls[requestedUrls.length - 1]?.searchParams.get("status"),
    ).toBeNull();

    unmount();

    // Scoped empty non-default status preserves repo when clicking Show all statuses.
    render(
      <MemoryRouter initialEntries={["/issues?repo=octo%2Fdemo&status=closed"]}>
        <App />
      </MemoryRouter>,
    );

    expect(
      await screen.findByText(
        "No Closed issues were found in the selected scope and time window (Status filter: Closed). Switch Status to All statuses or broaden the role, repository, agent, or time window filters.",
      ),
    ).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "Show all statuses" }));

    expect(
      await screen.findByText(
        "Try broadening the role, repository, agent, or time window filters.",
      ),
    ).toBeInTheDocument();
    expect(screen.getByLabelText("Lifecycle status")).toHaveValue("all");
    expect(
      screen.queryByRole("button", { name: "Show all statuses" }),
    ).not.toBeInTheDocument();
    const lastRequest = requestedUrls[requestedUrls.length - 1];
    expect(lastRequest?.searchParams.get("repo")).toBe("octo/demo");
    expect(lastRequest?.searchParams.get("status")).toBeNull();
  });

  it("shows unfiltered empty-state copy without Show all statuses when ?status=all has no rows", async () => {
    stubIssuesFetch(() => {
      const emptyPage: IssuesListResponse = {
        issues: [],
        next_cursor: null,
      };
      return new Response(JSON.stringify(emptyPage), {
        status: 200,
        headers: { "Content-Type": "application/json" },
      });
    });

    render(
      <MemoryRouter initialEntries={["/issues?status=all"]}>
        <App />
      </MemoryRouter>,
    );

    expect(
      await screen.findByText(
        "No tracked issue lifecycles have been recorded in the selected time window.",
      ),
    ).toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "Show all statuses" }),
    ).not.toBeInTheDocument();
  });

  it("renders contextual recency column headers and surfaces recency labels without hover across status views", async () => {
    const mergedPage: IssuesListResponse = {
      issues: [
        makeIssueSummary({
          repo: "timfpark/fabrica",
          issue_number: 701,
          issue_trace_id: "trace-701",
          status: "merged",
          merged_at: "2026-12-12T08:15:00Z",
          closed_at: "2026-12-12T08:15:00Z",
          updated_at: "2026-12-13T10:00:00Z",
        }),
        makeIssueSummary({
          repo: "timfpark/fabrica",
          issue_number: 702,
          issue_trace_id: "trace-702",
          status: "merged",
          merged_at: null,
          closed_at: null,
          updated_at: "2026-12-12T09:00:00Z",
        }),
      ],
      next_cursor: null,
    };

    const closedPage: IssuesListResponse = {
      issues: [
        makeIssueSummary({
          repo: "timfpark/fabrica",
          issue_number: 703,
          issue_trace_id: "trace-703",
          status: "closed",
          merged_at: null,
          closed_at: "2026-12-11T14:30:00Z",
          updated_at: "2026-12-13T10:00:00Z",
        }),
        makeIssueSummary({
          repo: "timfpark/fabrica",
          issue_number: 704,
          issue_trace_id: "trace-704",
          status: "closed",
          merged_at: null,
          closed_at: null,
          updated_at: "2026-12-11T12:00:00Z",
        }),
      ],
      next_cursor: null,
    };

    const allStatusesPage: IssuesListResponse = {
      issues: [
        mergedPage.issues[0]!,
        closedPage.issues[0]!,
        makeIssueSummary({
          repo: "timfpark/fabrica",
          issue_number: 705,
          issue_trace_id: "trace-705",
          status: "in_progress",
          merged_at: null,
          closed_at: null,
          updated_at: "2026-12-12T10:00:00Z",
        }),
      ],
      next_cursor: null,
    };

    stubIssuesFetch((url) => {
      const status = url.searchParams.get("status");
      const payload =
        status === "merged"
          ? mergedPage
          : status === "closed"
            ? closedPage
            : allStatusesPage;
      return new Response(JSON.stringify(payload), {
        status: 200,
        headers: { "Content-Type": "application/json" },
      });
    });

    render(
      <MemoryRouter initialEntries={["/issues"]}>
        <App />
      </MemoryRouter>,
    );

    const mergedTable = await screen.findByRole("table", {
      name: "Tracked issue lifecycles",
    });

    // Default Merged view uses "Merged" column header instead of static "Updated".
    expect(
      within(mergedTable).getByRole("columnheader", { name: "Merged" }),
    ).toBeInTheDocument();
    expect(
      within(mergedTable).queryByRole("columnheader", { name: "Updated" }),
    ).not.toBeInTheDocument();

    // Row with merged_at omits redundant inline "Merged" label; fallback row without merged_at surfaces "Updated".
    const mergedRowCells = within(
      within(mergedTable).getByRole("link", { name: "#701" }).closest("tr")!,
    ).getAllByRole("cell");
    const mergedRecencyCell = mergedRowCells[mergedRowCells.length - 1]!;
    expect(
      within(mergedRecencyCell).queryByText("Merged"),
    ).not.toBeInTheDocument();
    expect(
      within(mergedRecencyCell).queryByText("Updated"),
    ).not.toBeInTheDocument();

    const fallbackMergedRowCells = within(
      within(mergedTable).getByRole("link", { name: "#702" }).closest("tr")!,
    ).getAllByRole("cell");
    const fallbackMergedRecencyCell =
      fallbackMergedRowCells[fallbackMergedRowCells.length - 1]!;
    expect(
      within(fallbackMergedRecencyCell).getByText("Updated"),
    ).toBeInTheDocument();

    // Closed view uses "Closed" column header and surfaces "Updated" only on fallback rows.
    const statusSelect = screen.getByLabelText("Lifecycle status");
    fireEvent.change(statusSelect, { target: { value: "closed" } });

    const closedTable = await screen.findByRole("table", {
      name: "Tracked issue lifecycles",
    });
    await waitFor(() => {
      expect(
        within(closedTable).getByRole("link", { name: "#703" }),
      ).toBeInTheDocument();
    });
    expect(
      within(closedTable).getByRole("columnheader", { name: "Closed" }),
    ).toBeInTheDocument();

    const closedRowCells = within(
      within(closedTable).getByRole("link", { name: "#703" }).closest("tr")!,
    ).getAllByRole("cell");
    expect(
      within(closedRowCells[closedRowCells.length - 1]!).queryByText("Closed"),
    ).not.toBeInTheDocument();

    const fallbackClosedRowCells = within(
      within(closedTable).getByRole("link", { name: "#704" }).closest("tr")!,
    ).getAllByRole("cell");
    expect(
      within(
        fallbackClosedRowCells[fallbackClosedRowCells.length - 1]!,
      ).getByText("Updated"),
    ).toBeInTheDocument();

    // Mixed-status "All statuses" view uses "Last Activity" header and surfaces Merged / Closed / Updated per row.
    fireEvent.change(statusSelect, { target: { value: "all" } });

    const allTable = await screen.findByRole("table", {
      name: "Tracked issue lifecycles",
    });
    await waitFor(() => {
      expect(
        within(allTable).getByRole("link", { name: "#705" }),
      ).toBeInTheDocument();
    });
    expect(
      within(allTable).getByRole("columnheader", { name: "Last Activity" }),
    ).toBeInTheDocument();

    const allMergedCells = within(
      within(allTable).getByRole("link", { name: "#701" }).closest("tr")!,
    ).getAllByRole("cell");
    expect(
      within(allMergedCells[allMergedCells.length - 1]!).getByText("Merged"),
    ).toBeInTheDocument();

    const allClosedCells = within(
      within(allTable).getByRole("link", { name: "#703" }).closest("tr")!,
    ).getAllByRole("cell");
    expect(
      within(allClosedCells[allClosedCells.length - 1]!).getByText("Closed"),
    ).toBeInTheDocument();

    const allActiveCells = within(
      within(allTable).getByRole("link", { name: "#705" }).closest("tr")!,
    ).getAllByRole("cell");
    expect(
      within(allActiveCells[allActiveCells.length - 1]!).getByText("Updated"),
    ).toBeInTheDocument();
  });
});
