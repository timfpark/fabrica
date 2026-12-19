import {
  act,
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "@testing-library/react";
import { MemoryRouter, useLocation } from "react-router";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { components } from "../../api/client";
import {
  EVENT_SOURCE_CLOSED,
  EVENT_SOURCE_CONNECTING,
  EVENT_SOURCE_OPEN,
  SSE_EVENT_FLEET_UPDATED,
  SSE_EVENT_LIFECYCLE_UPDATED,
  SSE_EVENT_STREAM_RESYNC_REQUIRED,
  SSE_EVENT_TELEMETRY_EVENT,
} from "../../api/stream";
import { App } from "../../App";

type HealthResponse = components["schemas"]["HealthResponse"];
type FleetAgentsResponse = components["schemas"]["FleetAgentsResponse"];
type KpisSummaryResponse = components["schemas"]["KpisSummaryResponse"];
type ConwipCapacitySummary = components["schemas"]["ConwipCapacitySummary"];
type ThroughputSeriesResponse =
  components["schemas"]["ThroughputSeriesResponse"];
type ReviewsEffectivenessResponse =
  components["schemas"]["ReviewsEffectivenessResponse"];
type CiBaselinesResponse = components["schemas"]["CiBaselinesResponse"];
type DurationDistribution = components["schemas"]["DurationDistribution"];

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

function LocationProbe() {
  const location = useLocation();
  return (
    <output data-testid="location-probe">
      {`${location.pathname}${location.search}`}
    </output>
  );
}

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

function makeConwipCapacity(
  overrides: Partial<ConwipCapacitySummary> = {},
): ConwipCapacitySummary {
  return {
    active_conwip: 4,
    in_flight_count: 3,
    awaiting_human_merge_count: 1,
    escalated_count: 2,
    max_active_backlog_items: 8,
    repos_with_cap: 2,
    repos_total: 2,
    over_capacity: false,
    repos: [
      {
        repo: "octo/demo",
        active_conwip: 1,
        in_flight_count: 1,
        awaiting_human_merge_count: 0,
        escalated_count: 0,
        max_active_backlog_items: 3,
        cap_conflict: false,
        over_capacity: false,
      },
      {
        repo: "timfpark/fabrica",
        active_conwip: 3,
        in_flight_count: 2,
        awaiting_human_merge_count: 1,
        escalated_count: 2,
        max_active_backlog_items: 5,
        cap_conflict: false,
        over_capacity: false,
      },
    ],
    ...overrides,
  };
}

function aggregateCapacity(active: number): ConwipCapacitySummary {
  return makeConwipCapacity({
    active_conwip: active,
    in_flight_count: active,
    awaiting_human_merge_count: 0,
  });
}

function fabricaCapacity(active: number, escalated = 0): ConwipCapacitySummary {
  const counts = {
    active_conwip: active,
    in_flight_count: active - 1,
    awaiting_human_merge_count: 1,
    escalated_count: escalated,
    max_active_backlog_items: 5,
    over_capacity: false,
  };
  return makeConwipCapacity({
    ...counts,
    repos_with_cap: 1,
    repos_total: 1,
    repos: [{ ...counts, repo: "timfpark/fabrica", cap_conflict: false }],
  });
}

const followupExample: components["schemas"]["FollowupSummary"] = {
  completions: 4,
  measured_discoveries: 2,
  measured_filings: 2,
  total_proposed: 2,
  total_filed: 1,
  mean_proposed: 1,
  mean_filed: 0.5,
  zero_proposals: 1,
  zero_proposal_fraction: 0.5,
  skipped_or_failed: 1,
  unknown_discoveries: 1,
};

function makeKpisSummary(
  overrides: Partial<KpisSummaryResponse> = {},
): KpisSummaryResponse {
  return {
    merged_prs: 12,
    human_merged_prs: 3,
    active_conwip: 2,
    conwip_capacity: makeConwipCapacity(),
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
      first_pass_active_agent_execution_ms: makeDist(1_200_000),
      first_pass_remote_ci_wait_ms: makeDist(320_000),
      first_pass_peer_review_queue_wait_ms: makeDist(700_000),
      rework_active_agent_execution_ms: makeDist(300_000),
      rework_remote_ci_wait_ms: makeDist(100_000),
      rework_peer_review_queue_wait_ms: makeDist(80_000),
      human_wait_ms: makeDist(300_000),
      unattributed_gap_ms: makeDist(60_000),
      rework_ms: makeDist(480_000),
    },
    active_work: {
      issue_count: 2,
      in_progress_count: 0,
      awaiting_human_merge_count: 1,
      escalated_count: 1,
      total_active_agent_execution_ms: 1_800_000,
      total_human_wait_ms: 39_600_000,
    },
    escalations_by_reason: {
      ci_timeout: 2,
      "needs-human": 1,
    },
    total_ai_credits: 18.45,
    credits_per_merge: 1.54,
    tokens_per_merge: 42_500,
    backlog_row_malformed_count: 4,
    backlog_prerequisite_anomaly_count: 2,
    ...overrides,
  };
}

function makeReviewsEffectiveness(
  overrides: Partial<ReviewsEffectivenessResponse> = {},
): ReviewsEffectivenessResponse {
  return {
    groups: [
      {
        author_model: "claude-sonnet-4.6",
        reviewer_model: "gpt-5.4",
        review_count: 14,
        blocking_findings: 6,
        non_blocking_findings: 4,
        fixed_count: 7,
        disputed_count: 2,
        deferred_count: 1,
        first_pass_approval_rate: 0.714,
        mean_rework_rounds: 0.36,
        review_queue_wait_ms: makeDist(420_000, {
          count: 14,
          p50_ms: 360_000,
          p90_ms: 900_000,
          p95_ms: 1_200_000,
        }),
      },
    ],
    ...overrides,
  };
}

function makeCiBaselines(
  overrides: Partial<CiBaselinesResponse> = {},
): CiBaselinesResponse {
  return {
    groups: [
      {
        repo: "timfpark/fabrica",
        check_name: "rust-test",
        runner_label: "ubuntu-latest",
        branch_context: "pr",
        distribution: makeDist(120_000, {
          count: 15,
          p50_ms: 110_000,
          p90_ms: 180_000,
        }),
        recent_samples: [
          {
            ts: "2026-12-12T12:15:00Z",
            duration_ms: 115_000,
            conclusion: "success",
            head_sha: "eee555",
          },
          {
            ts: "2026-12-12T11:15:00Z",
            duration_ms: 105_000,
            conclusion: "failure",
            head_sha: "fff666",
          },
        ],
      },
      {
        repo: "timfpark/fabrica",
        check_name: "rust-test",
        runner_label: "ubuntu-latest",
        branch_context: "main",
        distribution: makeDist(130_000, {
          count: 8,
          p50_ms: 125_000,
          p90_ms: 190_000,
        }),
        recent_samples: [
          {
            ts: "2026-12-12T12:45:00Z",
            duration_ms: 125_000,
            conclusion: "success",
            merge_commit_sha: "ggg777",
          },
        ],
      },
    ],
    ...overrides,
  };
}

function makeThroughputSeries(
  overrides: Partial<ThroughputSeriesResponse> = {},
): ThroughputSeriesResponse {
  return {
    bucket: "hour",
    from: "2026-12-12T00:00:00Z",
    to: "2026-12-13T00:00:00Z",
    total_merged_prs: 12,
    total_autonomous_merged_prs: 9,
    total_human_merged_prs: 3,
    rate_per_bucket: 0.5,
    autonomous_rate_per_bucket: 0.375,
    human_rate_per_bucket: 0.125,
    buckets: [
      {
        bucket_start: "2026-12-12T00:00:00Z",
        bucket_end: "2026-12-12T01:00:00Z",
        merged_prs: 4,
        autonomous_merged_prs: 3,
        human_merged_prs: 1,
        is_partial: true,
      },
      {
        bucket_start: "2026-12-12T01:00:00Z",
        bucket_end: "2026-12-12T02:00:00Z",
        merged_prs: 5,
        autonomous_merged_prs: 4,
        human_merged_prs: 1,
        is_partial: false,
      },
      {
        bucket_start: "2026-12-12T02:00:00Z",
        bucket_end: "2026-12-12T03:00:00Z",
        merged_prs: 3,
        autonomous_merged_prs: 2,
        human_merged_prs: 1,
        is_partial: true,
      },
    ],
    ...overrides,
  };
}

type ActiveSeries = components["schemas"]["ActiveThroughputSeries"];
type ActiveSample = components["schemas"]["ActiveThroughputSample"];
const activePath = "/v1/kpis/active-throughput";
function sample(overrides: Partial<ActiveSample> = {}): ActiveSample {
  return {
    from: "2026-12-01T00:00:00Z",
    to: "2026-12-08T00:00:00Z",
    active_agents: 1,
    active_agent_hours: 4,
    author_hours: 4,
    reviewer_hours: 0,
    autonomous_merged_prs: 2,
    human_merged_prs: 0,
    autonomous_share: 1,
    unknown_merger: 0,
    unknown_author: 0,
    untracked_merges: 0,
    missing_intervals: 0,
    prs_per_active_agent_hour: 0.5,
    ...overrides,
  };
}

function activeSeries(overrides: Partial<ActiveSeries> = {}): ActiveSeries {
  return {
    bucket: "day",
    from: "2026-12-01T00:00:00Z",
    to: "2026-12-08T00:00:00Z",
    observed_at: "2026-12-08T00:00:00Z",
    evaluated: 0,
    truncated: false,
    revision: "snapshot",
    buckets: [],
    contributors: [],
    ...overrides,
  };
}

interface FetchStubOptions {
  readonly active?: (url: URL) => Response | Promise<Response>;
  readonly kpis?:
    KpisSummaryResponse | number | Error | (() => Response | Promise<Response>);
  readonly conwip?: () => Response | Promise<Response>;
  readonly throughput?: ThroughputSeriesResponse | number | Error;
  readonly reviews?: ReviewsEffectivenessResponse | number | Error;
  readonly ciBaselines?: CiBaselinesResponse | number | Error;
}

function stubKpisFetch(options: FetchStubOptions = {}) {
  const kpis = options.kpis ?? makeKpisSummary();
  const throughput = options.throughput ?? makeThroughputSeries();
  const reviews = options.reviews ?? makeReviewsEffectiveness();
  const ciBaselines = options.ciBaselines ?? makeCiBaselines();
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

      if (url.includes(activePath)) {
        return Promise.resolve(
          options.active?.(new URL(url)) ?? Response.json(activeSeries()),
        );
      }

      if (url.includes("/v1/kpis/throughput")) {
        if (throughput instanceof Error) {
          return Promise.reject(throughput);
        }
        if (typeof throughput === "number") {
          return Promise.resolve(new Response("{}", { status: throughput }));
        }
        const parsed = new URL(url, "http://127.0.0.1:5180");
        const requestedBucket = parsed.searchParams.get("bucket");
        const echoedBucket =
          requestedBucket === "hour" ||
          requestedBucket === "day" ||
          requestedBucket === "week"
            ? requestedBucket
            : throughput.bucket;
        return Promise.resolve(
          new Response(
            JSON.stringify({ ...throughput, bucket: echoedBucket }),
            {
              status: 200,
              headers: { "Content-Type": "application/json" },
            },
          ),
        );
      }

      if (url.includes("/v1/kpis/conwip") && options.conwip) {
        return Promise.resolve(options.conwip());
      }
      if (url.includes("/v1/kpis/summary")) {
        if (typeof kpis === "function") {
          return Promise.resolve(kpis());
        }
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

      if (url.includes("/v1/reviews/effectiveness")) {
        if (reviews instanceof Error) {
          return Promise.reject(reviews);
        }
        if (typeof reviews === "number") {
          return Promise.resolve(new Response("{}", { status: reviews }));
        }
        return Promise.resolve(
          new Response(JSON.stringify(reviews), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );
      }

      if (url.includes("/v1/baselines/ci")) {
        if (ciBaselines instanceof Error) {
          return Promise.reject(ciBaselines);
        }
        if (typeof ciBaselines === "number") {
          return Promise.resolve(new Response("{}", { status: ciBaselines }));
        }
        return Promise.resolve(
          new Response(JSON.stringify(ciBaselines), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );
      }

      return Promise.resolve(new Response("{}", { status: 404 }));
    });

  return { spy, recordedUrls };
}

function stubDynamicKpisFetch(
  handler: (url: URL) => Response | Promise<Response>,
  active: (url: URL) => Response | Promise<Response> = () =>
    Response.json(activeSeries()),
) {
  const recordedUrls: URL[] = [];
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
      recordedUrls.push(parsed);

      if (parsed.pathname === "/v1/health") {
        return Promise.resolve(
          new Response(JSON.stringify(makeHealth()), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );
      }
      if (parsed.pathname === "/v1/fleet/agents") {
        return Promise.resolve(
          new Response(JSON.stringify(makeFleet()), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );
      }

      return Promise.resolve(
        parsed.pathname === activePath ? active(parsed) : handler(parsed),
      );
    });

  return { spy, recordedUrls };
}

describe("KpisPage (/kpis)", () => {
  afterEach(() => {
    StubEventSource.instances = [];
    vi.useRealTimers();
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  it("refreshes an empty Stage 7 window with the server's completion sample and rates", async () => {
    vi.useFakeTimers();
    vi.stubGlobal("EventSource", StubEventSource);
    const kpis = makeKpisSummary({
      followups: {
        completions: 0,
        measured_discoveries: 0,
        measured_filings: 0,
        total_proposed: 0,
        total_filed: 0,
        mean_proposed: null,
        mean_filed: null,
        zero_proposals: 0,
        zero_proposal_fraction: null,
        skipped_or_failed: 0,
        unknown_discoveries: 0,
      },
    });
    stubKpisFetch({ kpis });
    render(
      <MemoryRouter initialEntries={["/kpis?repo=timfpark/fabrica"]}>
        <App />
      </MemoryRouter>,
    );
    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });
    const panel = screen.getByRole("region", { name: "Stage 7 follow-ups" });
    expect(panel).toHaveTextContent("Parent completions: 0");
    expect(within(panel).getAllByText(/Rate unavailable/)).toHaveLength(2);
    expect(panel).toHaveTextContent("Share unavailable");
    expect(panel).not.toHaveTextContent("%");

    kpis.followups = followupExample;
    await act(async () => {
      StubEventSource.instances[0]!.emitNamedEvent(SSE_EVENT_TELEMETRY_EVENT, {
        seq: 1,
        record: { event: "issue.completed", repo: "timfpark/fabrica" },
      });
      await vi.advanceTimersByTimeAsync(2_000);
    });
    expect(panel).toHaveTextContent("Parent completions: 4");
    expect(panel).toHaveTextContent("1 skipped or failed · 1 unknown");
    expect(
      within(panel).getByText("Proposals").nextElementSibling,
    ).toHaveTextContent("2 total · 1.00 per completion (2 measured)");
    expect(
      within(panel).getByText("Filings").nextElementSibling,
    ).toHaveTextContent("1 total · 0.50 per completion (2 measured)");
    expect(
      within(panel).getByText("Zero proposals").nextElementSibling,
    ).toHaveTextContent("1 total · 50.0% (2 measured checks)");
  });

  it("renders all-repository KPIs, escalations, AI spend, and omits retired Band 3 panels and endpoints", async () => {
    const { recordedUrls } = stubKpisFetch();

    const { container } = render(
      <MemoryRouter initialEntries={["/kpis"]}>
        <App streamStatus="live" />
      </MemoryRouter>,
    );

    expect(
      screen.getByRole("heading", { name: "Factory Metrics" }),
    ).toBeInTheDocument();
    expect(
      screen.getByRole("link", { name: "Factory Metrics" }),
    ).toHaveAttribute("aria-current", "page");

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

    // Band 2 window scope badge, ThroughputBarChart, Lead/Cycle Time table, and 8-bucket PhaseWaitStackedBar.
    expect(screen.getByTestId("band2-window-badge")).toHaveTextContent(
      "Window · Last 24h",
    );
    expect(screen.getByTestId("throughput-headline-rate")).toHaveTextContent(
      "0.5 PRs / hour",
    );
    expect(screen.getByTestId("throughput-autonomous-pill")).toHaveTextContent(
      "9 autonomous",
    );
    expect(screen.getByTestId("throughput-human-pill")).toHaveTextContent(
      "3 human-merged",
    );
    expect(
      screen.getByRole("table", {
        name: "Lead time and cycle time duration distributions",
      }),
    ).toBeInTheDocument();

    expect(
      screen.getByRole("img", {
        name: /8-bucket additive mean phase-wait breakdown/,
      }),
    ).toBeInTheDocument();
    expect(screen.getByTestId("phase-wait-scope")).toHaveTextContent(
      /Per-issue means over 4 of 12 merged issues with reconciled phase telemetry \(8 pre-telemetry excluded to prevent zero-dilution\)/,
    );

    // Retired orthogonal rework and active-work callouts are absent.
    expect(screen.queryByTestId("rework-callout")).not.toBeInTheDocument();
    expect(screen.queryByTestId("active-work-callout")).not.toBeInTheDocument();

    // Escalations & AI Spend panel is retained.
    expect(screen.getByText("ci_timeout")).toBeInTheDocument();
    expect(screen.getByText("needs-human")).toBeInTheDocument();
    expect(screen.getByText("1.54")).toBeInTheDocument();

    // Retired Band 3 panels and backlog parser anomaly counters are absent.
    expect(screen.queryByText("Backlog Lock Health")).not.toBeInTheDocument();
    expect(
      screen.queryByText("Rolling Command Baselines"),
    ).not.toBeInTheDocument();
    expect(screen.queryByText("backlog.row_malformed")).not.toBeInTheDocument();
    expect(
      screen.queryByText("backlog.prerequisite_anomaly"),
    ).not.toBeInTheDocument();

    // Zero requests made to retired endpoints on /kpis.
    expect(recordedUrls.some((url) => url.includes("/v1/locks/health"))).toBe(
      false,
    );
    expect(
      recordedUrls.some((url) => url.includes("/v1/baselines/commands")),
    ).toBe(false);

    // All-repo slice omits `repo` and `agent` from retained endpoints.
    for (const endpoint of [
      "/v1/kpis/summary",
      "/v1/kpis/throughput",
      "/v1/reviews/effectiveness",
      "/v1/baselines/ci",
    ]) {
      const url = recordedUrls.find((item) => item.includes(endpoint));
      expect(url).toBeDefined();
      expect(url).not.toContain("repo=");
      expect(url).not.toContain("agent=");
    }

    // Strict CSP: zero inline styles anywhere on the page.
    expect(container.querySelectorAll("[style]")).toHaveLength(0);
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

  it("renders top-level error notice with working Retry when /v1/kpis/summary fails", async () => {
    const { spy } = stubKpisFetch({
      kpis: new Error("kpis down"),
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

  it("shows the same productivity when fleet size, merges and hours double", async () => {
    stubKpisFetch({
      active: ({ searchParams }) => {
        const agents = searchParams.has("agent") ? 1 : 2;
        const summary = sample({
          active_agents: agents,
          autonomous_merged_prs: agents * 2,
          author_hours: agents * 4,
          active_agent_hours: agents * 4,
        });
        return Response.json(activeSeries({ evaluated: agents * 3, summary }));
      },
    });
    render(
      <MemoryRouter initialEntries={["/kpis?window=7d"]}>
        <App streamStatus="live" />
      </MemoryRouter>,
    );
    const all = await screen.findByTestId("productivity-summary");
    expect(all).toHaveTextContent("0.50 autonomous PRs / active agent-hour");
    expect(all).toHaveTextContent("4 autonomous merges / 8.00 measured hours");
    expect(all).toHaveTextContent("2 active agents");
    fireEvent.change(screen.getByRole("combobox", { name: "Agent" }), {
      target: { value: "octo-agent-alejandro[bot]" },
    });
    const single = await screen.findByTestId("productivity-summary");
    expect(single).toHaveTextContent("0.50 autonomous PRs / active agent-hour");
    expect(single).toHaveTextContent(
      "2 autonomous merges / 4.00 measured hours",
    );
  });

  it("separates measured zero from missing and zero exposure without fetching on inspection", async () => {
    const { recordedUrls } = stubKpisFetch({
      active: () =>
        Response.json(
          activeSeries({
            evaluated: 12,
            summary: sample({
              missing_intervals: 1,
              active_agent_hours: 12,
              autonomous_merged_prs: 6,
              prs_per_active_agent_hour: null,
            }),
            buckets: [
              {
                is_partial: true,
                sample: sample({ to: "2026-12-02T00:00:00Z" }),
              },
              {
                is_partial: false,
                sample: sample({
                  from: "2026-12-02T00:00:00Z",
                  to: "2026-12-03T00:00:00Z",
                  active_agent_hours: 0,
                  prs_per_active_agent_hour: null,
                }),
              },
              {
                is_partial: false,
                sample: sample({
                  from: "2026-12-03T00:00:00Z",
                  to: "2026-12-04T00:00:00Z",
                  missing_intervals: 1,
                  prs_per_active_agent_hour: null,
                }),
              },
              {
                is_partial: false,
                sample: sample({
                  from: "2026-12-04T00:00:00Z",
                  autonomous_merged_prs: 0,
                  prs_per_active_agent_hour: 0,
                }),
              },
            ],
          }),
        ),
    });
    render(
      <MemoryRouter initialEntries={["/kpis?window=7d"]}>
        <App streamStatus="live" />
      </MemoryRouter>,
    );
    const summary = await screen.findByTestId("productivity-summary");
    expect(summary).toHaveTextContent("Unavailable");
    expect(summary).toHaveTextContent("1 missing interval");
    const inspector = screen.getByTestId("productivity-inspector");
    expect(inspector).toHaveTextContent("0.00 PRs / active agent-hour");
    const chart = screen.getByRole("img", {
      name: /autonomous PRs per active agent-hour/,
    });
    expect(chart.querySelectorAll("circle")).toHaveLength(2);
    fireEvent.pointerOver(
      within(chart).getByText(/Partial bucket/).parentElement!,
    );
    expect(inspector).toHaveTextContent("0.50 PRs / active agent-hour");
    expect(inspector).toHaveTextContent("Sparse");
    fireEvent.change(screen.getByRole("slider"), { target: { value: "2" } });
    expect(inspector).toHaveTextContent("Unavailable");
    expect(inspector).toHaveTextContent("No measured hours");
    fireEvent.click(screen.getByText("Productivity data table"));
    expect(
      screen.getByRole("table", { name: "Autonomous delivery by period" }),
    ).toHaveTextContent("1 missing interval");
    expect(recordedUrls.filter((url) => url.includes(activePath))).toHaveLength(
      1,
    );
  });

  it("uses the weighted rolling sample and pins paged contributors to its exact scope and revision", async () => {
    const end = "2026-12-31T00:00:00Z";
    const start = "2026-12-24T00:00:00Z";
    const rolling = sample({
      from: start,
      to: end,
      autonomous_merged_prs: 2,
      active_agent_hours: 10,
      prs_per_active_agent_hour: 0.2,
    });
    const calls: URLSearchParams[] = [];
    stubKpisFetch({
      active: ({ searchParams }) => {
        calls.push(searchParams);
        const details = searchParams.has("samples");
        return Response.json(
          activeSeries({
            from: "2026-12-01T00:00:00Z",
            to: end,
            repo: "octo/demo",
            agent: "peer[bot]",
            evaluated: 5,
            rolling: "7d",
            summary: {
              ...rolling,
              from: "2026-12-01T00:00:00Z",
              active_agent_hours: 14,
              autonomous_merged_prs: 4,
              prs_per_active_agent_hour: 4 / 14,
            },
            buckets: [
              {
                is_partial: true,
                sample: sample({ to: "2026-12-03T00:00:00Z" }),
              },
              {
                is_partial: false,
                sample: sample({
                  from: start,
                  to: "2026-12-30T00:00:00Z",
                  autonomous_merged_prs: 1,
                  active_agent_hours: 1,
                  prs_per_active_agent_hour: 1,
                }),
              },
              {
                is_partial: false,
                sample: sample({
                  from: "2026-12-30T00:00:00Z",
                  to: end,
                  autonomous_merged_prs: 1,
                  active_agent_hours: 9,
                  prs_per_active_agent_hour: 1 / 9,
                }),
                rolling,
              },
            ],
            contributors: details
              ? [
                  {
                    kind: "merge",
                    repo: "octo/demo",
                    pr_number: 73,
                    issue_number: 12,
                    merger: "autonomous",
                    untracked: false,
                  },
                ]
              : [],
            next_cursor:
              details && !searchParams.has("cursor") ? "next:25" : null,
          }),
        );
      },
    });
    render(
      <MemoryRouter
        initialEntries={[
          "/kpis?repo=octo/demo&agent=peer%5Bbot%5D&window=30d&rolling=7d&model=m",
        ]}
      >
        <App streamStatus="live" />
      </MemoryRouter>,
    );
    expect(
      await screen.findByTestId("productivity-inspector"),
    ).toHaveTextContent("0.20 PRs / active agent-hour");
    expect(screen.getByTestId("productivity-summary")).toHaveTextContent(
      "0.29 autonomous PRs / active agent-hour",
    );
    expect(screen.getByText(/Model filter not applied/)).toBeVisible();
    expect(calls[0]?.has("model")).toBe(false);
    expect(calls[0]?.get("rolling")).toBe("7d");
    fireEvent.change(screen.getByRole("slider"), { target: { value: "1" } });
    expect(screen.getByTestId("productivity-inspector")).toHaveTextContent(
      "Insufficient lookback",
    );
    fireEvent.change(screen.getByRole("slider"), { target: { value: "3" } });
    expect(calls).toHaveLength(1);
    fireEvent.click(
      screen.getByRole("button", { name: "Period contributors" }),
    );
    expect(
      await screen.findByRole("link", { name: "Issue #12" }),
    ).toHaveAttribute(
      "href",
      "/issues/12?repo=octo%2Fdemo&agent=peer%5Bbot%5D&window=30d&rolling=7d&model=m",
    );
    expect(screen.getByRole("link", { name: "PR #73" })).toHaveAttribute(
      "href",
      "https://github.com/octo/demo/pull/73",
    );
    fireEvent.click(screen.getByRole("button", { name: "Next contributors" }));
    await waitFor(() => expect(calls).toHaveLength(3));
    expect(Object.fromEntries(calls[2]!)).toMatchObject({
      revision: "snapshot",
      sample_from: start,
      sample_to: end,
      cursor: "next:25",
      from: "2026-12-01T00:00:00Z",
      to: end,
      rolling: "7d",
      bucket: "day",
      repo: "octo/demo",
      agent: "peer[bot]",
      samples: "merges",
    });
  });

  it("keeps 90d calendar months and trailing selection across tabs without sending month to legacy throughput", async () => {
    const { recordedUrls } = stubKpisFetch();
    render(
      <MemoryRouter initialEntries={["/kpis"]}>
        <App streamStatus="live" />
      </MemoryRouter>,
    );
    expect(
      screen.getByRole("button", { name: "Trailing 7 days" }),
    ).toBeDisabled();
    fireEvent.click(screen.getByRole("button", { name: "90d" }));
    expect(screen.getByRole("button", { name: "Hour" })).toBeDisabled();
    fireEvent.click(screen.getByRole("button", { name: "Calendar month" }));
    fireEvent.click(screen.getByRole("button", { name: "Trailing 30 days" }));
    await screen.findByText("No productivity evidence");
    const params = new URL(
      recordedUrls.filter((url) => url.includes(activePath)).at(-1)!,
    ).searchParams;
    expect(params.get("bucket")).toBe("month");
    expect(params.get("rolling")).toBe("30d");
    expect(
      Date.parse(params.get("to")!) - Date.parse(params.get("from")!),
    ).toBe(90 * 86_400_000);
    expect(
      recordedUrls.filter((url) => url.includes("/v1/kpis/throughput")).at(-1),
    ).toContain("bucket=week");
    fireEvent.click(screen.getByRole("link", { name: "Fleet" }));
    expect(
      screen.getByRole("link", { name: "Factory Metrics" }),
    ).toHaveAttribute("href", "/kpis?window=90d&bucket=month&rolling=30d");
  });

  it("preserves trend controls through SSE resync and clears stale evidence on same-scope 404", async () => {
    vi.stubGlobal("EventSource", StubEventSource);
    const calls: URLSearchParams[] = [];
    stubKpisFetch({
      active: ({ searchParams }) => {
        calls.push(searchParams);
        return calls.length === 1
          ? Response.json(activeSeries({ evaluated: 4, summary: sample() }))
          : new Response("{}", { status: calls.length === 2 ? 503 : 404 });
      },
    });
    render(
      <MemoryRouter
        initialEntries={["/kpis?window=90d&bucket=month&rolling=7d"]}
      >
        <App />
      </MemoryRouter>,
    );
    await screen.findByTestId("productivity-summary");
    const resync = () =>
      act(() =>
        StubEventSource.instances
          .at(-1)!
          .emitNamedEvent(SSE_EVENT_STREAM_RESYNC_REQUIRED, {
            reason: "replay_window_exceeded",
            replay_window: 1000,
          }),
      );
    resync();
    expect(
      await screen.findByText("Productivity refresh failed"),
    ).toBeVisible();
    expect(screen.getByTestId("productivity-summary")).toBeVisible();
    resync();
    expect(
      await screen.findByText("Unable to load productivity"),
    ).toBeVisible();
    expect(
      screen.queryByTestId("productivity-summary"),
    ).not.toBeInTheDocument();
    expect(calls).toHaveLength(3);
    for (const query of calls) {
      expect(query.get("bucket")).toBe("month");
      expect(query.get("rolling")).toBe("7d");
    }
  });

  it("respects different API limits for custom ranges", async () => {
    const { recordedUrls } = stubKpisFetch();
    const view = render(
      <MemoryRouter
        initialEntries={[
          "/kpis?from=2026-01-01T00:00:00Z&to=2026-01-16T06:00:00Z&bucket=hour",
        ]}
      >
        <App streamStatus="live" />
      </MemoryRouter>,
    );
    await screen.findByText("No productivity evidence");
    expect(recordedUrls.find((url) => url.includes(activePath))).toContain(
      "bucket=hour",
    );
    expect(
      recordedUrls.find((url) => url.includes("/v1/kpis/throughput")),
    ).toContain("bucket=day");
    view.unmount();
    render(
      <MemoryRouter
        initialEntries={[
          "/kpis?from=2026-01-01T00:00:00Z&to=2026-06-01T00:00:00Z",
        ]}
      >
        <App streamStatus="live" />
      </MemoryRouter>,
    );
    expect(screen.getByText("Productivity unavailable")).toBeVisible();
    expect(await screen.findByTestId("throughput-headline-rate")).toBeVisible();
    expect(recordedUrls.filter((url) => url.includes(activePath))).toHaveLength(
      1,
    );
  });

  it("clears productivity on scope changes and ignores late results after failed and truncated reads", async () => {
    let finish!: (response: Response) => void;
    const delayed = new Promise<Response>((resolve) => {
      finish = resolve;
    });
    const loaded = () =>
      Response.json(activeSeries({ evaluated: 4, summary: sample() }));
    stubKpisFetch({
      active: ({ searchParams }) => {
        if (searchParams.has("agent"))
          return Response.json(
            activeSeries({ truncated: true, evaluated: 10000 }),
          );
        if (searchParams.get("repo") === "octo/demo") return delayed;
        if (searchParams.has("repo"))
          return new Response("{}", { status: 404 });
        return loaded();
      },
    });
    render(
      <MemoryRouter initialEntries={["/kpis"]}>
        <App streamStatus="live" />
      </MemoryRouter>,
    );
    expect(await screen.findByTestId("productivity-summary")).toBeVisible();
    const repo = screen.getByRole("combobox", { name: "Repository" });
    fireEvent.change(repo, { target: { value: "octo/demo" } });
    expect(
      screen.queryByTestId("productivity-summary"),
    ).not.toBeInTheDocument();
    fireEvent.change(repo, { target: { value: "timfpark/fabrica" } });
    expect(
      await screen.findByText("Unable to load productivity"),
    ).toBeVisible();
    await act(async () => {
      finish(loaded());
      await delayed;
    });
    expect(
      screen.queryByTestId("productivity-summary"),
    ).not.toBeInTheDocument();
    fireEvent.change(screen.getByRole("combobox", { name: "Agent" }), {
      target: { value: "octo-agent-alejandro[bot]" },
    });
    expect(await screen.findByText("Productivity truncated")).toBeVisible();
    expect(
      screen.queryByTestId("productivity-summary"),
    ).not.toBeInTheDocument();
  });

  it("manages ?bucket= URL persistence, omits defaults, disables Hour over 366 buckets with tooltip, and falls back automatically", async () => {
    const { recordedUrls } = stubKpisFetch();

    render(
      <MemoryRouter initialEntries={["/kpis?window=7d"]}>
        <App streamStatus="live" />
        <LocationProbe />
      </MemoryRouter>,
    );

    expect(screen.getByTestId("band2-window-badge")).toHaveTextContent(
      "Window · Last 7d",
    );

    const unitGroup = screen.getByRole("group", {
      name: "Throughput time unit",
    });
    const hourBtn = within(unitGroup).getByRole("button", { name: "Hour" });
    const dayBtn = within(unitGroup).getByRole("button", { name: "Day" });
    const weekBtn = within(unitGroup).getByRole("button", { name: "Week" });

    // Default for 7d is Day and ?bucket= is omitted from URL.
    expect(dayBtn).toHaveAttribute("aria-pressed", "true");
    expect(hourBtn).not.toBeDisabled();
    expect(screen.getByTestId("location-probe")).toHaveTextContent(
      "/kpis?window=7d",
    );
    await waitFor(() => {
      expect(
        recordedUrls.some(
          (url) =>
            url.includes("/v1/kpis/throughput") && url.includes("bucket=day"),
        ),
      ).toBe(true);
    });

    // Selecting non-default Hour persists ?bucket=hour in URL and fetches hourly series.
    fireEvent.click(hourBtn);
    expect(hourBtn).toHaveAttribute("aria-pressed", "true");
    expect(screen.getByTestId("location-probe")).toHaveTextContent(
      "/kpis?window=7d&bucket=hour",
    );
    await waitFor(() => {
      expect(
        recordedUrls.some(
          (url) =>
            url.includes("/v1/kpis/throughput") && url.includes("bucket=hour"),
        ),
      ).toBe(true);
    });

    // Switching to 30d disables Hour with explanatory tooltip, falls back to Day, and clears ?bucket=hour.
    fireEvent.click(screen.getByRole("button", { name: "30d" }));
    expect(screen.getByTestId("band2-window-badge")).toHaveTextContent(
      "Window · Last 30d",
    );
    expect(hourBtn).toBeDisabled();
    expect(hourBtn).toHaveAttribute(
      "title",
      "Hour view supports up to 15 days",
    );
    expect(dayBtn).toHaveAttribute("aria-pressed", "true");
    await waitFor(() => {
      expect(screen.getByTestId("location-probe")).toHaveTextContent(
        "/kpis?window=30d",
      );
    });

    // Selecting Week persists ?bucket=week; switching back to Day omits ?bucket=.
    fireEvent.click(weekBtn);
    expect(weekBtn).toHaveAttribute("aria-pressed", "true");
    expect(screen.getByTestId("location-probe")).toHaveTextContent(
      "/kpis?window=30d&bucket=week",
    );
    fireEvent.click(dayBtn);
    expect(screen.getByTestId("location-probe")).toHaveTextContent(
      "/kpis?window=30d",
    );
  });

  it("falls back automatically from ?bucket=hour on a >366-hour custom range and renders Custom range badge", async () => {
    const { recordedUrls } = stubKpisFetch();

    render(
      <MemoryRouter
        initialEntries={[
          "/kpis?from=2026-12-01T00:00:00Z&to=2026-12-20T00:00:00Z&bucket=hour",
        ]}
      >
        <App streamStatus="live" />
        <LocationProbe />
      </MemoryRouter>,
    );

    expect(screen.getByTestId("band2-window-badge")).toHaveTextContent(
      "Window · Custom range",
    );
    const unitGroup = screen.getByRole("group", {
      name: "Throughput time unit",
    });
    const hourBtn = within(unitGroup).getByRole("button", { name: "Hour" });
    const dayBtn = within(unitGroup).getByRole("button", { name: "Day" });

    expect(hourBtn).toBeDisabled();
    expect(hourBtn).toHaveAttribute(
      "title",
      "Hour view supports up to 15 days",
    );
    expect(dayBtn).toHaveAttribute("aria-pressed", "true");

    await waitFor(() => {
      const throughputCalls = recordedUrls.filter((u) =>
        u.includes("/v1/kpis/throughput"),
      );
      expect(throughputCalls.length).toBeGreaterThanOrEqual(1);
      expect(throughputCalls.every((u) => u.includes("bucket=day"))).toBe(true);
      expect(throughputCalls.some((u) => u.includes("bucket=hour"))).toBe(
        false,
      );
    });
    await waitFor(() => {
      expect(screen.getByTestId("location-probe").textContent).not.toContain(
        "bucket=",
      );
    });
  });

  it("renders Review Effectiveness calibration and dual-branch CI Baselines when post-merge main samples exist", async () => {
    const { recordedUrls } = stubKpisFetch();

    const { container } = render(
      <MemoryRouter initialEntries={["/kpis"]}>
        <App streamStatus="live" />
      </MemoryRouter>,
    );

    // Review Effectiveness table grouped by (author_model, reviewer_model).
    expect(await screen.findByText("claude-sonnet-4.6")).toBeInTheDocument();
    expect(screen.getByText("reviewed by gpt-5.4")).toBeInTheDocument();
    expect(screen.getByText("6B / 4NB")).toBeInTheDocument();
    expect(screen.getByText("70.0%")).toBeInTheDocument();
    expect(screen.getByText("20.0%")).toBeInTheDocument();
    expect(screen.getByText("10.0%")).toBeInTheDocument();
    expect(screen.getByText("71.4%")).toBeInTheDocument();
    expect(screen.getByText("0.36")).toBeInTheDocument();
    expect(screen.getByText("6m 00s / 15m 00s")).toBeInTheDocument();

    // Rolling CI Baselines paired pre-merge PR vs post-merge main + legend.
    const ciTable = screen.getByRole("table", {
      name: /Rolling CI check baselines/,
    });
    expect(
      within(ciTable).getByRole("columnheader", {
        name: "Pre-merge PR (p50 / p90)",
      }),
    ).toBeInTheDocument();
    expect(
      within(ciTable).getByRole("columnheader", {
        name: "Post-merge main (p50 / p90)",
      }),
    ).toBeInTheDocument();
    expect(
      within(ciTable).getByRole("columnheader", { name: "p50 delta" }),
    ).toBeInTheDocument();
    const branchLegend = screen.getByRole("list", {
      name: "Branch context legend",
    });
    expect(branchLegend).toBeInTheDocument();
    expect(within(branchLegend).getAllByRole("listitem")).toHaveLength(2);

    expect(screen.getByText("rust-test")).toBeInTheDocument();
    expect(screen.getByText("ubuntu-latest")).toBeInTheDocument();
    expect(screen.getByText("1m 50s / 3m 00s")).toBeInTheDocument();
    expect(screen.getByText("2m 05s / 3m 10s")).toBeInTheDocument();
    expect(screen.getByText("+15.0s")).toBeInTheDocument();

    expect(
      screen.getByRole("img", {
        name: /rust-test \(ubuntu-latest\) post-merge main trend: 1 sample at 2m 05s/,
      }),
    ).toBeInTheDocument();

    expect(
      recordedUrls.some((url) => url.includes("/v1/baselines/commands")),
    ).toBe(false);

    // Strict CSP invariant: zero inline styles anywhere on the page.
    expect(container.querySelectorAll("[style]")).toHaveLength(0);
  });

  it("streamlines CiBaselinesPanel when no post-merge main samples exist and preserves non-pr/non-main branch_context rows", async () => {
    stubKpisFetch({
      ciBaselines: {
        groups: [
          {
            repo: "timfpark/fabrica",
            check_name: "rust-test",
            runner_label: "ubuntu-latest",
            branch_context: "pr",
            distribution: makeDist(120_000, {
              count: 15,
              p50_ms: 110_000,
              p90_ms: 180_000,
            }),
            recent_samples: [
              {
                ts: "2026-12-12T12:15:00Z",
                duration_ms: 115_000,
                conclusion: "success",
              },
            ],
          },
          {
            repo: "timfpark/fabrica",
            check_name: "rust-test",
            runner_label: "ubuntu-latest",
            branch_context: "unknown",
            distribution: makeDist(95_000, {
              count: 4,
              p50_ms: 90_000,
              p90_ms: 140_000,
            }),
            recent_samples: [
              {
                ts: "2026-12-12T11:30:00Z",
                duration_ms: 90_000,
                conclusion: "success",
              },
            ],
          },
        ],
      },
    });

    const { container } = render(
      <MemoryRouter initialEntries={["/kpis"]}>
        <App streamStatus="live" />
      </MemoryRouter>,
    );

    const ciTable = await screen.findByRole("table", {
      name: "Rolling CI check baselines",
    });

    // Streamlined columns only; dual-branch columns and legend omitted.
    expect(
      within(ciTable).getByRole("columnheader", { name: "Repository" }),
    ).toBeInTheDocument();
    expect(
      within(ciTable).getByRole("columnheader", { name: "CI check" }),
    ).toBeInTheDocument();
    expect(
      within(ciTable).getByRole("columnheader", { name: "Runner" }),
    ).toBeInTheDocument();
    expect(
      within(ciTable).getByRole("columnheader", {
        name: "Duration (p50 / p90)",
      }),
    ).toBeInTheDocument();
    expect(
      within(ciTable).getByRole("columnheader", { name: "Samples (n)" }),
    ).toBeInTheDocument();
    expect(
      within(ciTable).getByRole("columnheader", { name: "Recent trend" }),
    ).toBeInTheDocument();

    expect(
      within(ciTable).queryByRole("columnheader", { name: /Post-merge main/ }),
    ).not.toBeInTheDocument();
    expect(
      within(ciTable).queryByRole("columnheader", { name: "p50 delta" }),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByLabelText("Branch context legend"),
    ).not.toBeInTheDocument();

    // Both the standard PR row and the distinct `unknown` context row render cleanly.
    const rows = within(ciTable).getAllByRole("row");
    expect(rows).toHaveLength(3); // 1 header + 2 data rows
    expect(rows[1]).toHaveTextContent("rust-test");
    expect(rows[1]).toHaveTextContent("1m 50s / 3m 00s");
    expect(rows[1]).toHaveTextContent("15");

    expect(rows[2]).toHaveTextContent("rust-test");
    expect(rows[2]).toHaveTextContent("unknown");
    expect(rows[2]).toHaveTextContent("1m 30s / 2m 20s");
    expect(rows[2]).toHaveTextContent("4");

    expect(
      screen.getByRole("img", {
        name: /rust-test \(ubuntu-latest\) unknown trend: 1 sample at 1m 30s/,
      }),
    ).toBeInTheDocument();
    expect(container.querySelectorAll("[style]")).toHaveLength(0);
  });

  it("renders non-pr/non-main branch_context groups as distinct rows alongside paired PR/main rows without skewing p50 delta", async () => {
    const baseGroups = makeCiBaselines().groups;
    stubKpisFetch({
      ciBaselines: {
        groups: [
          ...baseGroups,
          {
            repo: "timfpark/fabrica",
            check_name: "rust-test",
            runner_label: "ubuntu-latest",
            branch_context: "release",
            distribution: makeDist(200_000, {
              count: 3,
              p50_ms: 195_000,
              p90_ms: 240_000,
            }),
            recent_samples: [
              {
                ts: "2026-12-12T13:00:00Z",
                duration_ms: 195_000,
                conclusion: "success",
              },
            ],
          },
        ],
      },
    });

    render(
      <MemoryRouter initialEntries={["/kpis?repo=timfpark/fabrica"]}>
        <App streamStatus="live" />
      </MemoryRouter>,
    );

    const ciTable = await screen.findByRole("table", {
      name: /Rolling CI check baselines comparing pre-merge PR and post-merge main durations/,
    });

    const rows = within(ciTable).getAllByRole("row");
    expect(rows).toHaveLength(3); // header + paired PR/main row + distinct release row

    // Paired PR/main row preserves exact +15.0s delta without release contaminating PR.
    expect(rows[1]).toHaveTextContent("1m 50s / 3m 00s");
    expect(rows[1]).toHaveTextContent("2m 05s / 3m 10s");
    expect(rows[1]).toHaveTextContent("+15.0s");

    // Distinct release row shows its actual branch_context badge, duration, and neutral delta.
    expect(rows[2]).toHaveTextContent("rust-test");
    expect(rows[2]).toHaveTextContent("release");
    expect(rows[2]).toHaveTextContent("3m 15s / 4m 00s");
    expect(rows[2]).toHaveTextContent("n=3");
    expect(rows[2]).toHaveTextContent("—");
  });

  it("slices KPI summary, Review Effectiveness, and CI Baselines by repo and agent", async () => {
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

    expect(await screen.findByText("claude-sonnet-4.6")).toBeInTheDocument();
    expect(await screen.findByText("rust-test")).toBeInTheDocument();

    for (const endpoint of [
      "/v1/kpis/summary",
      "/v1/kpis/throughput",
      "/v1/reviews/effectiveness",
      "/v1/baselines/ci",
    ]) {
      const url = recordedUrls.find((item) => item.includes(endpoint));
      expect(url).toContain("repo=timfpark%2Ffabrica");
      expect(url).toContain("agent=octo-agent-alejandro%5Bbot%5D");
    }
  });

  it("isolates Review Effectiveness and CI Baselines empty/error states from core KPI failures", async () => {
    stubKpisFetch({
      kpis: 500,
      reviews: makeReviewsEffectiveness(),
      ciBaselines: { groups: [] },
    });

    render(
      <MemoryRouter initialEntries={["/kpis"]}>
        <App streamStatus="live" />
      </MemoryRouter>,
    );

    // Core KPI failure does not block Review Effectiveness or CI Baselines panels.
    expect(
      await screen.findByText("Unable to load engineering KPIs"),
    ).toBeInTheDocument();
    expect(await screen.findByText("claude-sonnet-4.6")).toBeInTheDocument();
    expect(
      await screen.findByText("No CI baselines recorded"),
    ).toBeInTheDocument();
  });

  it("renders untrusted model, CI check, runner, and branch_context strings safely without raw HTML injection", async () => {
    const xss = '<img src=x onerror="alert(1)"><script>bad()</script>';
    stubKpisFetch({
      reviews: makeReviewsEffectiveness({
        groups: [
          {
            ...makeReviewsEffectiveness().groups[0]!,
            author_model: xss,
            reviewer_model: `${xss}-rev`,
          },
        ],
      }),
      ciBaselines: makeCiBaselines({
        groups: [
          {
            ...makeCiBaselines().groups[0]!,
            check_name: `${xss}-ci`,
            runner_label: `${xss}-runner`,
            branch_context: `${xss}-ctx`,
          },
        ],
      }),
    });

    const { container } = render(
      <MemoryRouter initialEntries={["/kpis?repo=timfpark/fabrica"]}>
        <App streamStatus="live" />
      </MemoryRouter>,
    );

    expect(await screen.findByText(xss)).toBeInTheDocument();
    expect(screen.getByText(`${xss}-ci`)).toBeInTheDocument();
    expect(screen.getByText(`${xss}-runner`)).toBeInTheDocument();
    expect(screen.getAllByText(`${xss}-ctx`).length).toBeGreaterThanOrEqual(1);

    expect(container.querySelectorAll("script")).toHaveLength(0);
    expect(container.querySelectorAll("img")).toHaveLength(0);
    expect(container.querySelectorAll("[style]")).toHaveLength(0);
  });

  it("clears stale cross-scope data on pending/failed scope changes and discards stale responses across all retained /kpis panels", async () => {
    let resolveDemoKpis: ((response: Response) => void) | null = null;
    let resolveDemoThroughput: ((response: Response) => void) | null = null;
    let resolveDemoReviews: ((response: Response) => void) | null = null;
    let resolveDemoCi: ((response: Response) => void) | null = null;

    stubDynamicKpisFetch((url) => {
      const repo = url.searchParams.get("repo");
      const agent = url.searchParams.get("agent");

      if (repo === "octo/demo") {
        if (url.pathname === "/v1/kpis/summary") {
          return new Promise<Response>((resolve) => {
            resolveDemoKpis = resolve;
          });
        }
        if (url.pathname === "/v1/kpis/throughput") {
          return new Promise<Response>((resolve) => {
            resolveDemoThroughput = resolve;
          });
        }
        if (url.pathname === "/v1/reviews/effectiveness") {
          return new Promise<Response>((resolve) => {
            resolveDemoReviews = resolve;
          });
        }
        if (url.pathname === "/v1/baselines/ci") {
          return new Promise<Response>((resolve) => {
            resolveDemoCi = resolve;
          });
        }
      }

      if (agent === "octo-agent-beatriz[bot]") {
        return new Response(JSON.stringify({ message: "boom" }), {
          status: 500,
          headers: { "Content-Type": "application/json" },
        });
      }

      if (url.pathname === "/v1/kpis/summary") {
        return Response.json(
          makeKpisSummary({
            followups: {
              ...followupExample,
              measured_filings: 3,
              total_filed: 2,
              mean_filed: 2 / 3,
            },
          }),
        );
      }
      if (url.pathname === "/v1/kpis/throughput") {
        return new Response(JSON.stringify(makeThroughputSeries()), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }
      if (url.pathname === "/v1/reviews/effectiveness") {
        return new Response(JSON.stringify(makeReviewsEffectiveness()), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }
      if (url.pathname === "/v1/baselines/ci") {
        return new Response(JSON.stringify(makeCiBaselines()), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }
      return new Response("{}", { status: 404 });
    });

    render(
      <MemoryRouter initialEntries={["/kpis"]}>
        <App streamStatus="live" />
      </MemoryRouter>,
    );

    // Wait for initial All-repos scope to populate all four panels.
    expect(await screen.findByTestId("kpi-merged-prs")).toHaveTextContent("12");
    expect(
      screen.getByText("2 total · 0.67 per completion (3 measured)"),
    ).toBeInTheDocument();
    expect(
      screen.getByText("2 total · 1.00 per completion (2 measured)"),
    ).toBeInTheDocument();
    expect(
      await screen.findByTestId("throughput-headline-rate"),
    ).toHaveTextContent("0.5 PRs / hour");
    expect(await screen.findByText("claude-sonnet-4.6")).toBeInTheDocument();
    expect(await screen.findByText("rust-test")).toBeInTheDocument();

    // 1. Switch repository to octo/demo (pending promises) -> all four panels immediately clear stale data and show loading.
    const repoSelect = screen.getByRole("combobox", { name: "Repository" });
    await waitFor(() => {
      expect(
        within(repoSelect).getByRole("option", { name: "octo/demo" }),
      ).toBeInTheDocument();
    });
    fireEvent.change(repoSelect, { target: { value: "octo/demo" } });

    expect(screen.getByText("Loading live floor capacity")).toBeInTheDocument();
    expect(screen.getByText("Loading engineering KPIs")).toBeInTheDocument();
    expect(
      screen.queryByRole("region", { name: "Stage 7 follow-ups" }),
    ).toBeNull();
    expect(screen.getByText("Loading delivery throughput")).toBeInTheDocument();
    expect(
      screen.getByText("Loading review effectiveness"),
    ).toBeInTheDocument();
    expect(screen.getByText("Loading CI baselines")).toBeInTheDocument();
    expect(screen.queryByTestId("conwip-capacity-bar")).not.toBeInTheDocument();
    expect(screen.queryByTestId("kpi-merged-prs")).not.toBeInTheDocument();
    expect(
      screen.queryByTestId("throughput-headline-rate"),
    ).not.toBeInTheDocument();
    expect(screen.queryByText("claude-sonnet-4.6")).not.toBeInTheDocument();
    expect(screen.queryByText("rust-test")).not.toBeInTheDocument();

    // 2. Reject octo/demo requests with HTTP 500/404 -> full error notices appear with zero stale data.
    expect(resolveDemoKpis).not.toBeNull();
    expect(resolveDemoThroughput).not.toBeNull();
    expect(resolveDemoReviews).not.toBeNull();
    expect(resolveDemoCi).not.toBeNull();

    await act(async () => {
      resolveDemoKpis!(new Response("{}", { status: 500 }));
      resolveDemoThroughput!(new Response("{}", { status: 500 }));
      resolveDemoReviews!(new Response("{}", { status: 500 }));
      resolveDemoCi!(new Response("{}", { status: 404 }));
      await Promise.resolve();
    });

    expect(
      await screen.findByText("Unable to load live floor capacity"),
    ).toBeInTheDocument();
    expect(
      await screen.findByText("Unable to load engineering KPIs"),
    ).toBeInTheDocument();
    expect(
      screen.queryByRole("region", { name: "Stage 7 follow-ups" }),
    ).toBeNull();
    expect(
      await screen.findByText("Unable to load delivery throughput"),
    ).toBeInTheDocument();
    expect(
      await screen.findByText("Unable to load review effectiveness"),
    ).toBeInTheDocument();
    expect(
      await screen.findByText("Unable to load CI baselines"),
    ).toBeInTheDocument();
    expect(
      screen.queryByText("Live floor capacity refresh failed"),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByText("KPI summary refresh failed"),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByText("Delivery throughput refresh failed"),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByText("Review effectiveness refresh failed"),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByText("CI baselines refresh failed"),
    ).not.toBeInTheDocument();
    expect(screen.queryByTestId("conwip-capacity-bar")).not.toBeInTheDocument();
    expect(screen.queryByTestId("kpi-merged-prs")).not.toBeInTheDocument();
    expect(
      screen.queryByTestId("throughput-headline-rate"),
    ).not.toBeInTheDocument();
    expect(screen.queryByText("claude-sonnet-4.6")).not.toBeInTheDocument();
    expect(screen.queryByText("rust-test")).not.toBeInTheDocument();

    // 3. The failing agent slice clears windowed data but not repository capacity.
    fireEvent.change(repoSelect, { target: { value: "" } });
    expect(await screen.findByTestId("kpi-merged-prs")).toHaveTextContent("12");
    expect(
      await screen.findByTestId("throughput-headline-rate"),
    ).toHaveTextContent("0.5 PRs / hour");
    expect(await screen.findByText("claude-sonnet-4.6")).toBeInTheDocument();
    expect(await screen.findByText("rust-test")).toBeInTheDocument();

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

    expect(screen.getByTestId("conwip-aggregate")).toHaveTextContent("4 / 8");
    expect(
      await screen.findByText("Unable to load engineering KPIs"),
    ).toBeInTheDocument();
    expect(screen.getByTestId("conwip-aggregate")).toHaveTextContent("4 / 8");
    expect(screen.queryByText("Live floor capacity refresh failed")).toBeNull();
    expect(
      await screen.findByText("Unable to load delivery throughput"),
    ).toBeInTheDocument();
    expect(
      await screen.findByText("Unable to load review effectiveness"),
    ).toBeInTheDocument();
    expect(
      await screen.findByText("Unable to load CI baselines"),
    ).toBeInTheDocument();
    expect(screen.queryByTestId("kpi-merged-prs")).not.toBeInTheDocument();
    expect(
      screen.queryByTestId("throughput-headline-rate"),
    ).not.toBeInTheDocument();
    expect(screen.queryByText("claude-sonnet-4.6")).not.toBeInTheDocument();
    expect(screen.queryByText("rust-test")).not.toBeInTheDocument();
  });

  it("discards late-resolving responses from an abandoned scope across all retained /kpis panels", async () => {
    let resolveStaleKpis: ((response: Response) => void) | null = null;
    let resolveStaleThroughput: ((response: Response) => void) | null = null;
    let resolveStaleReviews: ((response: Response) => void) | null = null;
    let resolveStaleCi: ((response: Response) => void) | null = null;

    stubDynamicKpisFetch((url) => {
      const repo = url.searchParams.get("repo");
      if (repo === "octo/demo") {
        if (url.pathname === "/v1/kpis/summary") {
          return new Promise<Response>((resolve) => {
            resolveStaleKpis = resolve;
          });
        }
        if (url.pathname === "/v1/kpis/throughput") {
          return new Promise<Response>((resolve) => {
            resolveStaleThroughput = resolve;
          });
        }
        if (url.pathname === "/v1/reviews/effectiveness") {
          return new Promise<Response>((resolve) => {
            resolveStaleReviews = resolve;
          });
        }
        if (url.pathname === "/v1/baselines/ci") {
          return new Promise<Response>((resolve) => {
            resolveStaleCi = resolve;
          });
        }
      }

      if (url.pathname === "/v1/kpis/summary") {
        return new Response(
          JSON.stringify(
            makeKpisSummary({
              merged_prs: repo === "timfpark/fabrica" ? 7 : 12,
            }),
          ),
          {
            status: 200,
            headers: { "Content-Type": "application/json" },
          },
        );
      }
      if (url.pathname === "/v1/kpis/throughput") {
        return new Response(
          JSON.stringify(
            makeThroughputSeries({
              rate_per_bucket: repo === "timfpark/fabrica" ? 2.4 : 0.5,
              total_merged_prs: repo === "timfpark/fabrica" ? 7 : 12,
            }),
          ),
          {
            status: 200,
            headers: { "Content-Type": "application/json" },
          },
        );
      }
      if (url.pathname === "/v1/reviews/effectiveness") {
        return new Response(
          JSON.stringify(
            makeReviewsEffectiveness({
              groups: [
                {
                  ...makeReviewsEffectiveness().groups[0]!,
                  author_model:
                    repo === "timfpark/fabrica"
                      ? "active-fabrica-model"
                      : "claude-sonnet-4.6",
                },
              ],
            }),
          ),
          {
            status: 200,
            headers: { "Content-Type": "application/json" },
          },
        );
      }
      if (url.pathname === "/v1/baselines/ci") {
        return new Response(
          JSON.stringify(
            makeCiBaselines({
              groups: [
                {
                  ...makeCiBaselines().groups[0]!,
                  check_name:
                    repo === "timfpark/fabrica"
                      ? "active-fabrica-check"
                      : "rust-test",
                },
              ],
            }),
          ),
          {
            status: 200,
            headers: { "Content-Type": "application/json" },
          },
        );
      }
      return new Response("{}", { status: 404 });
    });

    render(
      <MemoryRouter initialEntries={["/kpis"]}>
        <App streamStatus="live" />
      </MemoryRouter>,
    );

    expect(await screen.findByTestId("kpi-merged-prs")).toHaveTextContent("12");

    const repoSelect = screen.getByRole("combobox", { name: "Repository" });
    await waitFor(() => {
      expect(
        within(repoSelect).getByRole("option", { name: "octo/demo" }),
      ).toBeInTheDocument();
    });

    // Switch to octo/demo (leaves requests pending), then immediately switch to timfpark/fabrica.
    fireEvent.change(repoSelect, { target: { value: "octo/demo" } });
    expect(resolveStaleKpis).not.toBeNull();
    expect(resolveStaleThroughput).not.toBeNull();
    expect(resolveStaleReviews).not.toBeNull();
    expect(resolveStaleCi).not.toBeNull();

    fireEvent.change(repoSelect, { target: { value: "timfpark/fabrica" } });

    expect(await screen.findByTestId("kpi-merged-prs")).toHaveTextContent("7");
    expect(
      await screen.findByTestId("throughput-headline-rate"),
    ).toHaveTextContent("2.4 PRs / hour");
    expect(await screen.findByText("active-fabrica-model")).toBeInTheDocument();
    expect(await screen.findByText("active-fabrica-check")).toBeInTheDocument();

    // Resolving the abandoned octo/demo requests must not overwrite active timfpark/fabrica state.
    await act(async () => {
      resolveStaleKpis!(
        new Response(JSON.stringify(makeKpisSummary({ merged_prs: 999 })), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        }),
      );
      resolveStaleThroughput!(
        new Response(
          JSON.stringify(
            makeThroughputSeries({
              rate_per_bucket: 99.9,
              total_merged_prs: 999,
            }),
          ),
          {
            status: 200,
            headers: { "Content-Type": "application/json" },
          },
        ),
      );
      resolveStaleReviews!(
        new Response(
          JSON.stringify(
            makeReviewsEffectiveness({
              groups: [
                {
                  ...makeReviewsEffectiveness().groups[0]!,
                  author_model: "stale-demo-model",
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
      resolveStaleCi!(
        new Response(
          JSON.stringify(
            makeCiBaselines({
              groups: [
                {
                  ...makeCiBaselines().groups[0]!,
                  check_name: "stale-demo-check",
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
      await Promise.resolve();
    });

    expect(screen.getByTestId("kpi-merged-prs")).toHaveTextContent("7");
    expect(screen.getByTestId("throughput-headline-rate")).toHaveTextContent(
      "2.4 PRs / hour",
    );
    expect(screen.getByText("active-fabrica-model")).toBeInTheDocument();
    expect(screen.getByText("active-fabrica-check")).toBeInTheDocument();
    expect(screen.queryByText("stale-demo-model")).not.toBeInTheDocument();
    expect(screen.queryByText("stale-demo-check")).not.toBeInTheDocument();
  });

  it("does not revive snapshots when returning to a window before its replacement loads", async () => {
    const { spy } = stubKpisFetch();
    render(
      <MemoryRouter initialEntries={["/kpis?window=24h"]}>
        <App streamStatus="live" />
      </MemoryRouter>,
    );
    await screen.findByTestId("kpi-merged-prs");
    await screen.findByTestId("throughput-headline-rate");
    await screen.findByText("rust-test");
    await screen.findByText("claude-sonnet-4.6");

    spy.mockRestore();
    const pending: ((response: Response) => void)[] = [];
    stubDynamicKpisFetch(
      () => new Promise<Response>((resolve) => pending.push(resolve)),
    );
    fireEvent.click(screen.getByRole("button", { name: "7d" }));
    fireEvent.click(screen.getByRole("button", { name: "24h" }));
    expect(pending).toHaveLength(8);
    expect(screen.getByText("Loading engineering KPIs")).toBeInTheDocument();
    expect(screen.getByText("Loading delivery throughput")).toBeInTheDocument();
    expect(screen.getByText("Loading CI baselines")).toBeInTheDocument();
    expect(
      screen.getByText("Loading review effectiveness"),
    ).toBeInTheDocument();
    await act(async () => {
      for (const resolve of pending)
        resolve(new Response("{}", { status: 503 }));
    });
    expect(screen.getAllByText(/HTTP 503/)).toHaveLength(4);
    expect(screen.queryByTestId("kpi-merged-prs")).toBeNull();
    expect(screen.queryByTestId("throughput-headline-rate")).toBeNull();
    expect(screen.queryByText("rust-test")).toBeNull();
    expect(screen.queryByText("claude-sonnet-4.6")).toBeNull();
    expect(screen.getByTestId("conwip-aggregate")).toHaveTextContent("4 / 8");
  });

  it("ignores superseded resyncs and recovers each KPI snapshot by retry after a 404", async () => {
    vi.stubGlobal("EventSource", StubEventSource);
    const snapshots = new Map<string, unknown>([
      ["/v1/kpis/summary", makeKpisSummary()],
      ["/v1/kpis/throughput", makeThroughputSeries()],
      [activePath, activeSeries({ evaluated: 4, summary: sample() })],
      ["/v1/baselines/ci", makeCiBaselines()],
      ["/v1/reviews/effectiveness", makeReviewsEffectiveness()],
    ]);
    const pending: ((response: Response) => void)[] = [];
    let mode: "success" | "pending" | "missing" = "success";
    const load = ({ pathname }: URL) => {
      if (mode === "pending") {
        return new Promise<Response>((resolve) => pending.push(resolve));
      }
      return mode === "missing"
        ? new Response("{}", { status: 404 })
        : Response.json(snapshots.get(pathname));
    };
    stubDynamicKpisFetch(load, load);
    render(
      <MemoryRouter initialEntries={["/kpis"]}>
        <App />
      </MemoryRouter>,
    );
    const resync = () =>
      act(() =>
        StubEventSource.instances
          .at(-1)!
          .emitNamedEvent(SSE_EVENT_STREAM_RESYNC_REQUIRED, {
            reason: "replay_window_exceeded",
            replay_window: 1000,
          }),
      );
    await screen.findByTestId("productivity-summary");
    mode = "pending";
    resync();
    await waitFor(() => expect(pending).toHaveLength(snapshots.size));
    mode = "missing";
    resync();
    await waitFor(() =>
      expect(screen.getAllByText(/HTTP 404/)).toHaveLength(6),
    );
    expect(screen.queryByTestId("conwip-aggregate")).toBeNull();
    expect(screen.queryByTestId("kpi-merged-prs")).toBeNull();
    expect(screen.queryByTestId("throughput-headline-rate")).toBeNull();
    expect(screen.queryByTestId("productivity-summary")).toBeNull();
    expect(screen.queryByText("rust-test")).toBeNull();
    expect(screen.queryByText("claude-sonnet-4.6")).toBeNull();

    mode = "success";
    const retries = screen.getAllByRole("button", {
      name: /^Retry( productivity)?$/,
    });
    expect(retries).toHaveLength(snapshots.size);
    for (const button of retries) fireEvent.click(button);
    await screen.findByTestId("kpi-merged-prs");
    await screen.findByTestId("productivity-summary");
    await screen.findByTestId("throughput-headline-rate");
    await screen.findByText("rust-test");
    await screen.findByText("claude-sonnet-4.6");
    await act(async () => {
      for (const resolve of pending)
        resolve(new Response("{}", { status: 404 }));
    });
    expect(screen.getByTestId("conwip-aggregate")).toHaveTextContent("4 / 8");
    expect(screen.getByTestId("kpi-merged-prs")).toHaveTextContent("12");
    expect(screen.getByTestId("throughput-headline-rate")).toHaveTextContent(
      "0.5 PRs / hour",
    );
    expect(screen.getByTestId("productivity-summary")).toBeInTheDocument();
    expect(screen.getByText("rust-test")).toBeInTheDocument();
    expect(screen.getByText("claude-sonnet-4.6")).toBeInTheDocument();
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("clears CI baselines and review effectiveness on same-scope HTTP 404 but retains both on transient errors", async () => {
    vi.useFakeTimers();
    vi.stubGlobal("EventSource", undefined);
    let { spy } = stubKpisFetch();

    async function pollWith(error: number | Error) {
      spy.mockRestore();
      spy = stubKpisFetch({ ciBaselines: error, reviews: error }).spy;
      await act(async () => {
        await vi.advanceTimersByTimeAsync(60_000);
      });
    }

    render(
      <MemoryRouter initialEntries={["/kpis"]}>
        <App />
      </MemoryRouter>,
    );
    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(screen.getByText("rust-test")).toBeInTheDocument();
    expect(screen.getByText("claude-sonnet-4.6")).toBeInTheDocument();

    for (const error of [500, new Error("network down")]) {
      await pollWith(error);
      const message = error instanceof Error ? /Unable to reach/ : /HTTP 500/;
      expect(screen.getAllByText(message)).toHaveLength(2);
      expect(screen.getByText("rust-test")).toBeInTheDocument();
      expect(screen.getByText("claude-sonnet-4.6")).toBeInTheDocument();
      expect(
        screen.getByText("CI baselines refresh failed"),
      ).toBeInTheDocument();
      expect(
        screen.getByText("Review effectiveness refresh failed"),
      ).toBeInTheDocument();
    }

    await pollWith(404);
    expect(screen.getAllByText(/HTTP 404/)).toHaveLength(2);
    expect(screen.queryByText("rust-test")).not.toBeInTheDocument();
    expect(screen.queryByText("claude-sonnet-4.6")).not.toBeInTheDocument();
    expect(screen.getByText("Unable to load CI baselines")).toBeInTheDocument();
    expect(
      screen.getByText("Unable to load review effectiveness"),
    ).toBeInTheDocument();
  });

  it("retains last-known same-scope metrics under inline refresh-error notices on poll failure across all retained /kpis panels", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-12-13T10:00:00.000Z"));
    vi.stubGlobal("EventSource", undefined);

    let kpisAttempt = 0;
    let throughputAttempt = 0;
    let reviewsAttempt = 0;
    let ciAttempt = 0;

    stubDynamicKpisFetch((url) => {
      if (url.pathname === "/v1/kpis/summary") {
        kpisAttempt += 1;
        if (kpisAttempt === 2) {
          return new Response("{}", { status: 503 });
        }
        return new Response(
          JSON.stringify(
            makeKpisSummary({ merged_prs: kpisAttempt >= 3 ? 15 : 12 }),
          ),
          {
            status: 200,
            headers: { "Content-Type": "application/json" },
          },
        );
      }
      if (url.pathname === "/v1/kpis/throughput") {
        throughputAttempt += 1;
        if (throughputAttempt === 2) {
          return new Response("{}", { status: 503 });
        }
        return new Response(
          JSON.stringify(
            makeThroughputSeries({
              bucket: "day",
              rate_per_bucket: throughputAttempt >= 3 ? 5.1 : 4.3,
              total_merged_prs: throughputAttempt >= 3 ? 15 : 12,
            }),
          ),
          {
            status: 200,
            headers: { "Content-Type": "application/json" },
          },
        );
      }
      if (url.pathname === "/v1/reviews/effectiveness") {
        reviewsAttempt += 1;
        if (reviewsAttempt === 2) {
          return new Response("{}", { status: 503 });
        }
        return new Response(JSON.stringify(makeReviewsEffectiveness()), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }
      if (url.pathname === "/v1/baselines/ci") {
        ciAttempt += 1;
        if (ciAttempt === 2) {
          return new Response("{}", { status: 503 });
        }
        return new Response(JSON.stringify(makeCiBaselines()), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }
      return new Response("{}", { status: 404 });
    });

    render(
      <MemoryRouter initialEntries={["/kpis?window=7d"]}>
        <App />
      </MemoryRouter>,
    );

    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(screen.getByTestId("kpi-merged-prs")).toHaveTextContent("12");
    expect(screen.getByTestId("throughput-headline-rate")).toHaveTextContent(
      "4.3 PRs / day",
    );
    expect(screen.getByText("claude-sonnet-4.6")).toBeInTheDocument();
    expect(screen.getByText("rust-test")).toBeInTheDocument();

    // Trigger same-scope 60s poll refresh which returns HTTP 503 across all four endpoints.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(60_000);
    });

    // Last-known data remains visible alongside inline refresh-error notices.
    expect(screen.getByTestId("kpi-merged-prs")).toHaveTextContent("12");
    expect(screen.getByTestId("throughput-headline-rate")).toHaveTextContent(
      "4.3 PRs / day",
    );
    expect(screen.getByText("claude-sonnet-4.6")).toBeInTheDocument();
    expect(screen.getByText("rust-test")).toBeInTheDocument();
    expect(screen.getByText("KPI summary refresh failed")).toBeInTheDocument();
    expect(
      screen.getByText("Delivery throughput refresh failed"),
    ).toBeInTheDocument();
    expect(
      screen.getByText("Review effectiveness refresh failed"),
    ).toBeInTheDocument();
    expect(screen.getByText("CI baselines refresh failed")).toBeInTheDocument();

    // Next same-scope poll recovers cleanly and clears inline error banners.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(60_000);
    });

    expect(screen.getByTestId("kpi-merged-prs")).toHaveTextContent("15");
    expect(screen.getByTestId("throughput-headline-rate")).toHaveTextContent(
      "5.1 PRs / day",
    );
    expect(
      screen.queryByText("KPI summary refresh failed"),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByText("Delivery throughput refresh failed"),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByText("Review effectiveness refresh failed"),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByText("CI baselines refresh failed"),
    ).not.toBeInTheDocument();
  });

  it("recomputes rolling preset timeBounds across all retained /kpis panels on poll refresh", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-12-13T10:00:00.000Z"));
    vi.stubGlobal("EventSource", undefined);

    const { recordedUrls } = stubKpisFetch();

    render(
      <MemoryRouter initialEntries={["/kpis?window=7d"]}>
        <App />
      </MemoryRouter>,
    );

    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });
    // Slow poll interval on /kpis is 60s.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(60_000);
    });

    const endpoints = [
      activePath,
      "/v1/kpis/summary",
      "/v1/kpis/throughput",
      "/v1/reviews/effectiveness",
      "/v1/baselines/ci",
    ];
    for (const endpoint of endpoints) {
      const bounds = recordedUrls
        .filter((url) => url.includes(endpoint))
        .map((url) => {
          const parsed = new URL(url);
          return {
            from: parsed.searchParams.get("from"),
            to: parsed.searchParams.get("to"),
          };
        });
      expect(bounds).toEqual([
        {
          from: "2026-12-06T10:00:00.000Z",
          to: "2026-12-13T10:00:00.000Z",
        },
        {
          from: "2026-12-06T10:01:00.000Z",
          to: "2026-12-13T10:01:00.000Z",
        },
      ]);
    }
    expect(
      recordedUrls.some(
        (url) =>
          url.includes("/v1/locks/health") ||
          url.includes("/v1/baselines/commands"),
      ),
    ).toBe(false);
  });

  it("keeps explicit custom timeBounds fixed across all retained /kpis panels on poll refresh", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-12-13T10:00:00.000Z"));
    vi.stubGlobal("EventSource", undefined);

    const { recordedUrls } = stubKpisFetch();

    render(
      <MemoryRouter
        initialEntries={[
          "/kpis?from=2026-12-10T00:00:00Z&to=2026-12-12T00:00:00Z",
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

    const endpoints = [
      activePath,
      "/v1/kpis/summary",
      "/v1/kpis/throughput",
      "/v1/reviews/effectiveness",
      "/v1/baselines/ci",
    ];
    for (const endpoint of endpoints) {
      const bounds = recordedUrls
        .filter((url) => url.includes(endpoint))
        .map((url) => {
          const parsed = new URL(url);
          return {
            from: parsed.searchParams.get("from"),
            to: parsed.searchParams.get("to"),
          };
        });
      expect(bounds).toEqual([
        {
          from: "2026-12-10T00:00:00Z",
          to: "2026-12-12T00:00:00Z",
        },
        {
          from: "2026-12-10T00:00:00Z",
          to: "2026-12-12T00:00:00Z",
        },
      ]);
    }
  });

  it("clears prior throughput series immediately when switching ?bucket= unit and discards stale bucket responses", async () => {
    let resolveDayRequest: ((response: Response) => void) | null = null;

    stubDynamicKpisFetch((url) => {
      if (url.pathname === "/v1/kpis/throughput") {
        const bucket = url.searchParams.get("bucket");
        if (bucket === "day") {
          return new Promise<Response>((resolve) => {
            resolveDayRequest = resolve;
          });
        }
        return new Response(
          JSON.stringify(
            makeThroughputSeries({
              bucket: bucket === "week" ? "week" : "hour",
              rate_per_bucket: bucket === "week" ? 14.0 : 0.5,
            }),
          ),
          {
            status: 200,
            headers: { "Content-Type": "application/json" },
          },
        );
      }
      if (url.pathname === "/v1/kpis/summary") {
        return new Response(JSON.stringify(makeKpisSummary()), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }
      if (url.pathname === "/v1/reviews/effectiveness") {
        return new Response(JSON.stringify(makeReviewsEffectiveness()), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }
      if (url.pathname === "/v1/baselines/ci") {
        return new Response(JSON.stringify(makeCiBaselines()), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }
      return new Response("{}", { status: 404 });
    });

    render(
      <MemoryRouter initialEntries={["/kpis"]}>
        <App streamStatus="live" />
      </MemoryRouter>,
    );

    expect(
      await screen.findByTestId("throughput-headline-rate"),
    ).toHaveTextContent("0.5 PRs / hour");

    const unitGroup = screen.getByRole("group", {
      name: "Throughput time unit",
    });

    // Switch to Day (pending) -> immediately clears hourly series and displays loading notice.
    fireEvent.click(within(unitGroup).getByRole("button", { name: "Day" }));
    expect(screen.getByText("Loading delivery throughput")).toBeInTheDocument();
    expect(
      screen.queryByTestId("throughput-headline-rate"),
    ).not.toBeInTheDocument();
    expect(resolveDayRequest).not.toBeNull();

    // Immediately switch to Week (resolves quickly) -> displays weekly series.
    fireEvent.click(within(unitGroup).getByRole("button", { name: "Week" }));
    expect(
      await screen.findByTestId("throughput-headline-rate"),
    ).toHaveTextContent("14.0 PRs / week");

    // Late-resolving abandoned Day response must not overwrite active Week series.
    await act(async () => {
      resolveDayRequest!(
        new Response(
          JSON.stringify(
            makeThroughputSeries({ bucket: "day", rate_per_bucket: 99.9 }),
          ),
          {
            status: 200,
            headers: { "Content-Type": "application/json" },
          },
        ),
      );
      await Promise.resolve();
    });

    expect(screen.getByTestId("throughput-headline-rate")).toHaveTextContent(
      "14.0 PRs / week",
    );
  });

  it("clears previously loaded throughput series when a same-scope refresh returns HTTP 404", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-12-13T10:00:00.000Z"));
    vi.stubGlobal("EventSource", undefined);

    let throughputAttempt = 0;

    stubDynamicKpisFetch((url) => {
      if (url.pathname === "/v1/kpis/throughput") {
        throughputAttempt += 1;
        if (throughputAttempt === 2) {
          return new Response("{}", { status: 404 });
        }
        return new Response(
          JSON.stringify(
            makeThroughputSeries({
              bucket: "day",
              rate_per_bucket: throughputAttempt >= 3 ? 6.2 : 4.3,
              total_merged_prs: throughputAttempt >= 3 ? 18 : 12,
            }),
          ),
          {
            status: 200,
            headers: { "Content-Type": "application/json" },
          },
        );
      }
      if (url.pathname === "/v1/kpis/summary") {
        return new Response(JSON.stringify(makeKpisSummary()), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }
      if (url.pathname === "/v1/reviews/effectiveness") {
        return new Response(JSON.stringify(makeReviewsEffectiveness()), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }
      if (url.pathname === "/v1/baselines/ci") {
        return new Response(JSON.stringify(makeCiBaselines()), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }
      return new Response("{}", { status: 404 });
    });

    render(
      <MemoryRouter initialEntries={["/kpis?window=7d"]}>
        <App />
      </MemoryRouter>,
    );

    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(screen.getByTestId("throughput-headline-rate")).toHaveTextContent(
      "4.3 PRs / day",
    );
    expect(screen.getByTestId("throughput-bar-chart")).toBeInTheDocument();

    // Same-scope 60s poll returns HTTP 404 -> prior throughput chart must be cleared immediately.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(60_000);
    });

    expect(
      screen.queryByTestId("throughput-bar-chart"),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByTestId("throughput-headline-rate"),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByText("Delivery throughput refresh failed"),
    ).not.toBeInTheDocument();
    expect(
      screen.getByText("Unable to load delivery throughput"),
    ).toBeInTheDocument();
    expect(screen.getByText(/HTTP 404/)).toBeInTheDocument();

    // Next poll succeeds -> throughput chart recovers cleanly.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(60_000);
    });

    expect(screen.getByTestId("throughput-headline-rate")).toHaveTextContent(
      "6.2 PRs / day",
    );
    expect(
      screen.queryByText("Unable to load delivery throughput"),
    ).not.toBeInTheDocument();
  });

  it("renders Band 1 Live Floor Capacity with Live · right now badge, CONWIP gauges, and /issues?status=... click-throughs", async () => {
    stubKpisFetch();

    const { container } = render(
      <MemoryRouter initialEntries={["/kpis"]}>
        <App streamStatus="live" />
      </MemoryRouter>,
    );

    const band1 = screen.getByTestId("kpis-band-1");
    expect(
      within(band1).getByRole("heading", { name: "Live Floor Capacity" }),
    ).toBeInTheDocument();
    expect(within(band1).getByTestId("band1-live-badge")).toHaveTextContent(
      "Live · right now",
    );
    expect(
      within(band1).queryByTestId("band1-agent-scope-note"),
    ).not.toBeInTheDocument();

    const aggregate = await within(band1).findByTestId("conwip-aggregate");
    expect(aggregate).toHaveTextContent("4 / 8");
    expect(
      within(aggregate).getByRole("link", { name: /In Flight/i }),
    ).toHaveAttribute("href", "/issues?status=in_progress,awaiting_review");
    expect(
      within(aggregate).getByRole("link", { name: /Held by Human Merge/i }),
    ).toHaveAttribute("href", "/issues?status=awaiting_human_merge");
    expect(
      within(aggregate).getByTestId("conwip-escalated-link"),
    ).toHaveAttribute("href", "/issues?status=escalated");

    const fabricaRow = within(band1).getByTestId(
      "conwip-repo-timfpark/fabrica",
    );
    expect(fabricaRow).toHaveTextContent("3 / 5");
    expect(
      within(fabricaRow).getByRole("link", { name: /In Flight/i }),
    ).toHaveAttribute(
      "href",
      "/issues?status=in_progress,awaiting_review&repo=timfpark%2Ffabrica",
    );

    // Band 1 appears before Band 2 in DOM order.
    const band2 = screen.getByTestId("kpis-band-2");
    expect(
      band1.compareDocumentPosition(band2) & Node.DOCUMENT_POSITION_FOLLOWING,
    ).toBeTruthy();

    expect(container.querySelectorAll("[style]")).toHaveLength(0);
    expect(container.querySelectorAll("svg text")).toHaveLength(0);
  });

  it("renders inline repository-scoped note in Band 1 when ?agent= is active and escapes untrusted agent strings", async () => {
    const xssAgent = '<script>alert("xss")</script>bot';
    stubKpisFetch();

    const { container } = render(
      <MemoryRouter
        initialEntries={[
          `/kpis?repo=timfpark/fabrica&agent=${encodeURIComponent(xssAgent)}`,
        ]}
      >
        <App streamStatus="live" />
      </MemoryRouter>,
    );

    const note = await screen.findByTestId("band1-agent-scope-note");
    expect(note).toHaveTextContent(
      `Floor capacity is repository-scoped; Band 2–3 metrics are filtered to ${xssAgent}`,
    );
    expect(container.querySelectorAll("script")).toHaveLength(0);
    expect(container.querySelectorAll("[style]")).toHaveLength(0);
  });

  it("debounces fleet.updated and lifecycle.updated SSE frames (2s) to refresh only Band 1 without conflating Band 2-3 metrics", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-12-13T10:00:00.000Z"));
    vi.stubGlobal("EventSource", StubEventSource);

    let kpisSummaryCalls = 0;
    let conwipCalls = 0;
    let throughputCalls = 0;
    let reviewsCalls = 0;
    let ciCalls = 0;

    stubDynamicKpisFetch((url) => {
      if (url.pathname === "/v1/kpis/summary") {
        kpisSummaryCalls += 1;
        return Response.json(
          makeKpisSummary({ conwip_capacity: fabricaCapacity(2) }),
        );
      }
      if (url.pathname === "/v1/kpis/conwip") {
        conwipCalls += 1;
        return Response.json(fabricaCapacity(4, 1));
      }
      if (url.pathname === "/v1/kpis/throughput") {
        throughputCalls += 1;
        return new Response(JSON.stringify(makeThroughputSeries()), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }
      if (url.pathname === "/v1/reviews/effectiveness") {
        reviewsCalls += 1;
        return new Response(JSON.stringify(makeReviewsEffectiveness()), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }
      if (url.pathname === "/v1/baselines/ci") {
        ciCalls += 1;
        return new Response(JSON.stringify(makeCiBaselines()), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }
      return new Response("{}", { status: 404 });
    });

    render(
      <MemoryRouter initialEntries={["/kpis?repo=timfpark/fabrica"]}>
        <App />
      </MemoryRouter>,
    );

    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });

    const fabricaRow = screen.getByTestId("conwip-repo-timfpark/fabrica");
    expect(fabricaRow).toHaveTextContent("2 / 5");
    expect(screen.getByTestId("kpi-merged-prs")).toHaveTextContent("12");
    expect(kpisSummaryCalls).toBe(1);
    expect(conwipCalls).toBe(0);
    expect(throughputCalls).toBe(1);
    expect(reviewsCalls).toBe(1);
    expect(ciCalls).toBe(1);

    const stream = StubEventSource.instances[0]!;
    expect(stream).toBeDefined();

    // 1. Out-of-scope repo frame and unrelated telemetry.event frame must NOT trigger a refresh.
    await act(async () => {
      stream.emitNamedEvent(
        SSE_EVENT_FLEET_UPDATED,
        {
          agent: {
            ...makeFleet().agents[1]!,
            repo: "octo/demo",
          },
        },
        "10",
      );
      stream.emitNamedEvent(
        SSE_EVENT_TELEMETRY_EVENT,
        {
          event: {
            event_id: "evt-1",
            ts: "2026-12-13T10:00:01Z",
            level: "info",
            event: "stage.started",
            repo: "timfpark/fabrica",
            agent: "octo-agent-alejandro[bot]",
          },
        },
        "11",
      );
      await vi.advanceTimersByTimeAsync(2_500);
    });
    expect(conwipCalls).toBe(0);

    // 2. Burst of fleet.updated + lifecycle.updated frames within 2s coalesces into ONE refresh after 2s.
    await act(async () => {
      stream.emitNamedEvent(
        SSE_EVENT_FLEET_UPDATED,
        { agent: makeFleet().agents[0]! },
        "12",
      );
      await vi.advanceTimersByTimeAsync(1_000);
    });
    expect(conwipCalls).toBe(0);

    await act(async () => {
      stream.emitNamedEvent(
        SSE_EVENT_LIFECYCLE_UPDATED,
        {
          lifecycle: {
            repo: "timfpark/fabrica",
            issue_number: 387,
            issue_trace_id: "trace-387",
            status: "in_progress",
            rework_cycles: 0,
            escalation_count: 0,
            total_ai_credits: 0,
            updated_at: "2026-12-13T10:00:04Z",
            participants: [],
          },
        },
        "13",
      );
      // 1.5s after the second frame (still inside 2s debounce window) -> no fetch yet.
      await vi.advanceTimersByTimeAsync(1_500);
    });
    expect(conwipCalls).toBe(0);

    // Remaining 500ms elapses -> single debounced Band 1 refresh executes.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(500);
    });

    expect(kpisSummaryCalls).toBe(1);
    expect(conwipCalls).toBe(1);
    // Band 1 updated to fresh live capacity.
    expect(
      screen.getByTestId("conwip-repo-timfpark/fabrica"),
    ).toHaveTextContent("4 / 5");
    expect(
      within(screen.getByTestId("conwip-repo-timfpark/fabrica")).getByTestId(
        "conwip-escalated-link",
      ),
    ).toHaveTextContent("1");
    // Band 2-3 windowed metrics and panels were NOT mutated or re-fetched.
    expect(screen.getByTestId("kpi-merged-prs")).toHaveTextContent("12");
    expect(throughputCalls).toBe(1);
    expect(reviewsCalls).toBe(1);
    expect(ciCalls).toBe(1);
  });

  it("retains last-known Band 1 capacity under an inline refresh error on SSE refresh failure without disrupting Band 2-3", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-12-13T10:00:00.000Z"));
    vi.stubGlobal("EventSource", StubEventSource);

    const liveQueries: string[] = [];

    const { recordedUrls } = stubDynamicKpisFetch((url) => {
      if (url.pathname === "/v1/kpis/summary") {
        return Response.json(makeKpisSummary());
      }
      if (url.pathname === "/v1/kpis/conwip") {
        liveQueries.push(url.search);
        return liveQueries.length === 1
          ? new Response("{}", { status: 503 })
          : Response.json(makeConwipCapacity());
      }
      if (url.pathname === "/v1/kpis/throughput") {
        return new Response(JSON.stringify(makeThroughputSeries()), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }
      if (url.pathname === "/v1/reviews/effectiveness") {
        return new Response(JSON.stringify(makeReviewsEffectiveness()), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }
      if (url.pathname === "/v1/baselines/ci") {
        return new Response(JSON.stringify(makeCiBaselines()), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }
      return new Response("{}", { status: 404 });
    });

    render(
      <MemoryRouter initialEntries={["/kpis"]}>
        <App />
      </MemoryRouter>,
    );

    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });

    expect(screen.getByTestId("conwip-aggregate")).toHaveTextContent("4 / 8");

    await act(async () => {
      StubEventSource.instances[0]!.emitNamedEvent(
        SSE_EVENT_FLEET_UPDATED,
        { agent: makeFleet().agents[0]! },
        "20",
      );
      await vi.advanceTimersByTimeAsync(2_000);
    });

    expect(screen.getByTestId("conwip-aggregate")).toHaveTextContent("4 / 8");
    expect(
      screen.getByText("Live floor capacity refresh failed"),
    ).toBeInTheDocument();
    expect(
      screen.queryByText("KPI summary refresh failed"),
    ).not.toBeInTheDocument();
    expect(screen.getByTestId("kpi-merged-prs")).toHaveTextContent("12");

    // Clicking Retry recovers Band 1 cleanly without touching Band 2-3.
    await act(async () => {
      fireEvent.click(
        within(screen.getByTestId("kpis-band-1")).getByRole("button", {
          name: "Retry",
        }),
      );
      await vi.advanceTimersByTimeAsync(0);
    });

    expect(
      screen.queryByText("Live floor capacity refresh failed"),
    ).not.toBeInTheDocument();
    expect(screen.getByTestId("conwip-aggregate")).toHaveTextContent("4 / 8");
    expect(liveQueries).toEqual(["", ""]);
    expect(
      recordedUrls.filter((url) => url.pathname === "/v1/kpis/summary"),
    ).toHaveLength(1);
  });

  it("cancels pending Band 1 SSE debounce timers when switching repository scope", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-12-13T10:00:00.000Z"));
    vi.stubGlobal("EventSource", StubEventSource);

    const kpisSummaryRepos: Array<string | null> = [];

    const { recordedUrls } = stubDynamicKpisFetch((url) => {
      if (url.pathname === "/v1/kpis/summary") {
        kpisSummaryRepos.push(url.searchParams.get("repo"));
        return new Response(JSON.stringify(makeKpisSummary()), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }
      if (url.pathname === "/v1/kpis/throughput") {
        return new Response(JSON.stringify(makeThroughputSeries()), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }
      if (url.pathname === "/v1/reviews/effectiveness") {
        return new Response(JSON.stringify(makeReviewsEffectiveness()), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }
      if (url.pathname === "/v1/baselines/ci") {
        return new Response(JSON.stringify(makeCiBaselines()), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }
      return new Response("{}", { status: 404 });
    });

    render(
      <MemoryRouter initialEntries={["/kpis"]}>
        <App />
      </MemoryRouter>,
    );

    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(kpisSummaryRepos).toEqual([null]);

    // Queue a debounced SSE refresh for All repositories, then switch to octo/demo after 1s.
    await act(async () => {
      StubEventSource.instances[0]!.emitNamedEvent(
        SSE_EVENT_FLEET_UPDATED,
        { agent: makeFleet().agents[0]! },
        "30",
      );
      await vi.advanceTimersByTimeAsync(1_000);
    });

    const repoSelect = screen.getByRole("combobox", { name: "Repository" });
    fireEvent.change(repoSelect, { target: { value: "octo/demo" } });

    await act(async () => {
      await vi.advanceTimersByTimeAsync(2_500);
    });

    // Only the initial All-repos fetch and the new octo/demo scope fetch fired (abandoned timer cancelled).
    expect(kpisSummaryRepos).toEqual([null, "octo/demo"]);
    expect(
      recordedUrls.filter((url) => url.pathname === "/v1/kpis/conwip"),
    ).toHaveLength(0);
  });

  it("subscribes to repository-wide SSE frames on /kpis when ?agent= is active so another agent's capacity change refreshes Band 1 while preserving agent filtering elsewhere", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-12-13T10:00:00.000Z"));
    vi.stubGlobal("EventSource", StubEventSource);

    let kpisSummaryCalls = 0;

    const { recordedUrls } = stubDynamicKpisFetch((url) => {
      if (url.pathname === "/v1/kpis/summary") {
        kpisSummaryCalls += 1;
        return Response.json(
          makeKpisSummary({ conwip_capacity: fabricaCapacity(2) }),
        );
      }
      if (url.pathname === "/v1/kpis/conwip") {
        return Response.json(fabricaCapacity(4));
      }
      if (url.pathname === "/v1/kpis/throughput") {
        return new Response(JSON.stringify(makeThroughputSeries()), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }
      if (url.pathname === "/v1/reviews/effectiveness") {
        return new Response(JSON.stringify(makeReviewsEffectiveness()), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }
      if (url.pathname === "/v1/baselines/ci") {
        return new Response(JSON.stringify(makeCiBaselines()), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }
      return new Response("{}", { status: 404 });
    });

    render(
      <MemoryRouter
        initialEntries={[
          "/kpis?repo=timfpark/fabrica&agent=octo-agent-alejandro%5Bbot%5D",
        ]}
      >
        <App />
      </MemoryRouter>,
    );

    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });

    expect(StubEventSource.instances).toHaveLength(1);
    const kpisStream = StubEventSource.instances[0]!;
    const kpisStreamUrl = new URL(kpisStream.url, "http://127.0.0.1:5180");
    expect(kpisStreamUrl.pathname).toBe("/v1/stream/events");
    expect(kpisStreamUrl.searchParams.get("repo")).toBe("timfpark/fabrica");
    expect(kpisStreamUrl.searchParams.get("agent")).toBeNull();

    // Analytical Band 2-3 endpoints still preserve the ?agent= filter.
    for (const pathname of [
      "/v1/kpis/summary",
      "/v1/kpis/throughput",
      "/v1/reviews/effectiveness",
      "/v1/baselines/ci",
    ]) {
      const match = recordedUrls.find((u) => u.pathname === pathname);
      expect(match?.searchParams.get("agent")).toBe(
        "octo-agent-alejandro[bot]",
      );
    }

    expect(
      screen.getByTestId("conwip-repo-timfpark/fabrica"),
    ).toHaveTextContent("2 / 5");
    expect(screen.getByTestId("kpi-merged-prs")).toHaveTextContent("12");

    // Capacity change originating from a DIFFERENT agent in the same repo refreshes Band 1.
    await act(async () => {
      kpisStream.emitNamedEvent(
        SSE_EVENT_LIFECYCLE_UPDATED,
        {
          lifecycle: {
            repo: "timfpark/fabrica",
            issue_number: 410,
            issue_trace_id: "trace-410",
            status: "in_progress",
            owner_agent: "octo-agent-beatriz[bot]",
            rework_cycles: 0,
            escalation_count: 0,
            total_ai_credits: 0,
            updated_at: "2026-12-13T10:00:01Z",
            participants: ["octo-agent-beatriz[bot]"],
          },
        },
        "40",
      );
      await vi.advanceTimersByTimeAsync(2_000);
    });

    expect(kpisSummaryCalls).toBe(1);
    expect(
      recordedUrls
        .filter((url) => url.pathname === "/v1/kpis/conwip")
        .map((url) => [...url.searchParams]),
    ).toEqual([[["repo", "timfpark/fabrica"]]]);
    expect(
      screen.getByTestId("conwip-repo-timfpark/fabrica"),
    ).toHaveTextContent("4 / 5");
    expect(screen.getByTestId("kpi-merged-prs")).toHaveTextContent("12");

    // Navigating to Fleet preserves ?agent= in the SSE subscription for other views.
    await act(async () => {
      fireEvent.click(screen.getByRole("link", { name: "Fleet" }));
      await vi.advanceTimersByTimeAsync(0);
    });

    expect(StubEventSource.instances).toHaveLength(2);
    const fleetStreamUrl = new URL(
      StubEventSource.instances[1]!.url,
      "http://127.0.0.1:5180",
    );
    expect(fleetStreamUrl.searchParams.get("repo")).toBe("timfpark/fabrica");
    expect(fleetStreamUrl.searchParams.get("agent")).toBe(
      "octo-agent-alejandro[bot]",
    );
  });

  it("keeps the All repositories debounce, in-flight read and queued refresh across window and agent changes", async () => {
    vi.useFakeTimers();
    vi.stubGlobal("EventSource", StubEventSource);
    let resolveLive!: (response: Response) => void;
    let resolveAgent!: (response: Response) => void;
    let summaries = 0;
    let liveReads = 0;
    const { recordedUrls } = stubKpisFetch({
      kpis: () => {
        summaries += 1;
        if (summaries === 3) {
          return new Promise<Response>((resolve) => {
            resolveAgent = resolve;
          });
        }
        return Response.json(
          makeKpisSummary({
            merged_prs: summaries,
            conwip_capacity: aggregateCapacity(summaries === 1 ? 4 : 2),
          }),
        );
      },
      conwip: () => {
        liveReads += 1;
        if (liveReads === 1) {
          return new Promise<Response>((resolve) => {
            resolveLive = resolve;
          });
        }
        return Response.json(aggregateCapacity(6));
      },
    });
    render(
      <MemoryRouter initialEntries={["/kpis?window=24h"]}>
        <App />
      </MemoryRouter>,
    );
    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });
    const heartbeat = (id: string) =>
      StubEventSource.instances[0]!.emitNamedEvent(
        SSE_EVENT_FLEET_UPDATED,
        { agent: makeFleet().agents[0]! },
        id,
      );
    await act(async () => {
      heartbeat("41");
      await vi.advanceTimersByTimeAsync(1_000);
    });
    fireEvent.click(screen.getByRole("button", { name: "7d" }));
    expect(screen.getByTestId("conwip-aggregate")).toHaveTextContent("4 / 8");
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1_000);
    });
    expect(screen.getByTestId("kpi-merged-prs")).toHaveTextContent("2");
    expect(screen.getByTestId("conwip-aggregate")).toHaveTextContent("4 / 8");
    expect(liveReads).toBe(1);

    await act(async () => {
      heartbeat("42");
      await vi.advanceTimersByTimeAsync(2_000);
    });
    fireEvent.change(screen.getByRole("combobox", { name: "Agent" }), {
      target: { value: "octo-agent-alejandro[bot]" },
    });
    expect(screen.getByTestId("conwip-aggregate")).toHaveTextContent("4 / 8");
    expect(screen.getByText("Loading engineering KPIs")).toBeInTheDocument();
    expect(liveReads).toBe(1);
    await act(async () => {
      resolveLive(Response.json(aggregateCapacity(5)));
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(screen.getByTestId("conwip-aggregate")).toHaveTextContent("6 / 8");
    await act(async () => {
      resolveAgent(Response.json(makeKpisSummary({ merged_prs: 17 })));
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(screen.getByTestId("kpi-merged-prs")).toHaveTextContent("17");
    expect(screen.getByTestId("conwip-aggregate")).toHaveTextContent("6 / 8");
    expect(summaries).toBe(3);
    expect(
      recordedUrls
        .filter((url) => url.includes("/v1/kpis/conwip"))
        .map((url) => new URL(url).search),
    ).toEqual(["", ""]);
  });

  it("allows live retry before initial hydration and ignores the late summary's capacity", async () => {
    vi.useFakeTimers();
    vi.stubGlobal("EventSource", StubEventSource);
    let resolveSummary!: (response: Response) => void;
    let liveReads = 0;
    stubKpisFetch({
      kpis: () =>
        new Promise<Response>((resolve) => {
          resolveSummary = resolve;
        }),
      conwip: () => {
        liveReads += 1;
        return liveReads === 1
          ? new Response("{}", { status: 404 })
          : Response.json(fabricaCapacity(4));
      },
    });
    render(
      <MemoryRouter initialEntries={["/kpis?repo=timfpark/fabrica"]}>
        <App />
      </MemoryRouter>,
    );
    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
      StubEventSource.instances[0]!.emitNamedEvent(
        SSE_EVENT_FLEET_UPDATED,
        { agent: makeFleet().agents[0]! },
        "43",
      );
      await vi.advanceTimersByTimeAsync(2_000);
    });
    const band = within(screen.getByTestId("kpis-band-1"));
    expect(band.getByText(/HTTP 404/)).toBeInTheDocument();
    await act(async () => {
      fireEvent.click(band.getByRole("button", { name: "Retry" }));
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(
      screen.getByTestId("conwip-repo-timfpark/fabrica"),
    ).toHaveTextContent("4 / 5");
    expect(screen.getByText("Loading engineering KPIs")).toBeInTheDocument();
    await act(async () => {
      resolveSummary(
        Response.json(makeKpisSummary({ conwip_capacity: fabricaCapacity(2) })),
      );
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(
      screen.getByTestId("conwip-repo-timfpark/fabrica"),
    ).toHaveTextContent("4 / 5");
    expect(screen.getByTestId("kpi-merged-prs")).toHaveTextContent("12");
  });

  it("updates completion metrics without replacing capacity while a live read is in flight", async () => {
    vi.useFakeTimers();
    vi.stubGlobal("EventSource", StubEventSource);
    let resolveLive!: (response: Response) => void;
    let summaries = 0;
    stubKpisFetch({
      kpis: () => {
        summaries += 1;
        return Response.json(
          makeKpisSummary({
            merged_prs: summaries,
            conwip_capacity: aggregateCapacity(summaries === 1 ? 4 : 2),
          }),
        );
      },
      conwip: () =>
        new Promise<Response>((resolve) => {
          resolveLive = resolve;
        }),
    });
    render(
      <MemoryRouter initialEntries={["/kpis"]}>
        <App />
      </MemoryRouter>,
    );
    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
      const stream = StubEventSource.instances[0]!;
      stream.emitNamedEvent(
        SSE_EVENT_FLEET_UPDATED,
        { agent: makeFleet().agents[0]! },
        "45",
      );
      await vi.advanceTimersByTimeAsync(2_000);
      stream.emitNamedEvent(SSE_EVENT_TELEMETRY_EVENT, {
        seq: 1,
        record: { event: "issue.completed", repo: "timfpark/fabrica" },
      });
      await vi.advanceTimersByTimeAsync(2_000);
    });
    expect(screen.getByTestId("kpi-merged-prs")).toHaveTextContent("2");
    expect(screen.getByTestId("conwip-aggregate")).toHaveTextContent("4 / 8");
    await act(async () => {
      resolveLive(Response.json(aggregateCapacity(6)));
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(screen.getByTestId("conwip-aggregate")).toHaveTextContent("6 / 8");
  });

  it("does not restore capacity from a late completion summary after a live 404", async () => {
    vi.useFakeTimers();
    vi.stubGlobal("EventSource", StubEventSource);
    let resolveCompletion!: (response: Response) => void;
    let summaries = 0;
    stubKpisFetch({
      kpis: () => {
        summaries += 1;
        if (summaries === 1) return Response.json(makeKpisSummary());
        return new Promise<Response>((resolve) => {
          resolveCompletion = resolve;
        });
      },
      conwip: () => new Response("{}", { status: 404 }),
    });
    render(
      <MemoryRouter initialEntries={["/kpis"]}>
        <App />
      </MemoryRouter>,
    );
    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
      StubEventSource.instances[0]!.emitNamedEvent(SSE_EVENT_TELEMETRY_EVENT, {
        seq: 1,
        record: { event: "issue.completed", repo: "timfpark/fabrica" },
      });
      await vi.advanceTimersByTimeAsync(2_000);
    });
    expect(summaries).toBe(2);
    expect(screen.getByTestId("conwip-aggregate")).toHaveTextContent("4 / 8");
    await act(async () => {
      StubEventSource.instances[0]!.emitNamedEvent(
        SSE_EVENT_FLEET_UPDATED,
        { agent: makeFleet().agents[0]! },
        "44",
      );
      await vi.advanceTimersByTimeAsync(2_000);
    });
    expect(screen.queryByTestId("conwip-capacity-bar")).toBeNull();
    await act(async () => {
      resolveCompletion(Response.json(makeKpisSummary({ merged_prs: 18 })));
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(screen.getByTestId("kpi-merged-prs")).toHaveTextContent("18");
    expect(screen.queryByTestId("conwip-capacity-bar")).toBeNull();
    expect(screen.getByText(/HTTP 404/)).toBeInTheDocument();
  });

  it("bounds Band 1 SSE refresh max wait during continuous heartbeat traffic before the stream becomes quiet", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-12-13T10:00:00.000Z"));
    vi.stubGlobal("EventSource", StubEventSource);

    let conwipCalls = 0;

    stubDynamicKpisFetch((url) => {
      if (url.pathname === "/v1/kpis/summary") {
        return Response.json(
          makeKpisSummary({ conwip_capacity: aggregateCapacity(2) }),
        );
      }
      if (url.pathname === "/v1/kpis/conwip") {
        conwipCalls += 1;
        return Response.json(aggregateCapacity(conwipCalls === 1 ? 5 : 6));
      }
      if (url.pathname === "/v1/kpis/throughput") {
        return new Response(JSON.stringify(makeThroughputSeries()), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }
      if (url.pathname === "/v1/reviews/effectiveness") {
        return new Response(JSON.stringify(makeReviewsEffectiveness()), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }
      if (url.pathname === "/v1/baselines/ci") {
        return new Response(JSON.stringify(makeCiBaselines()), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }
      return new Response("{}", { status: 404 });
    });

    render(
      <MemoryRouter initialEntries={["/kpis"]}>
        <App />
      </MemoryRouter>,
    );

    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });

    expect(conwipCalls).toBe(0);
    expect(screen.getByTestId("conwip-aggregate")).toHaveTextContent("2 / 8");

    const stream = StubEventSource.instances[0]!;

    // Emit matching frames every 1s (shorter than the 2s trailing debounce) for 5s.
    for (let sec = 0; sec < 4; sec += 1) {
      await act(async () => {
        stream.emitNamedEvent(
          SSE_EVENT_FLEET_UPDATED,
          { agent: makeFleet().agents[sec % 2]! },
          String(50 + sec),
        );
        await vi.advanceTimersByTimeAsync(1_000);
      });
      expect(conwipCalls).toBe(0);
    }

    // Emit frame at t=4s and advance to t=5s (max-wait ceiling) while traffic is still continuous.
    await act(async () => {
      stream.emitNamedEvent(
        SSE_EVENT_FLEET_UPDATED,
        { agent: makeFleet().agents[0]! },
        "54",
      );
      await vi.advanceTimersByTimeAsync(1_000);
    });

    // Band 1 refreshed at the 5s max-wait bound before the stream went quiet.
    expect(conwipCalls).toBe(1);
    expect(screen.getByTestId("conwip-aggregate")).toHaveTextContent("5 / 8");

    // One final frame followed by quiet settles via the 2s trailing debounce without double-firing.
    await act(async () => {
      stream.emitNamedEvent(
        SSE_EVENT_FLEET_UPDATED,
        { agent: makeFleet().agents[1]! },
        "55",
      );
      await vi.advanceTimersByTimeAsync(1_500);
    });
    expect(conwipCalls).toBe(1);

    await act(async () => {
      await vi.advanceTimersByTimeAsync(500);
    });
    expect(conwipCalls).toBe(2);
    expect(screen.getByTestId("conwip-aggregate")).toHaveTextContent("6 / 8");

    // Advancing past another max-wait window with no new frames causes zero extra fetches.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(6_000);
    });
    expect(conwipCalls).toBe(2);
  });

  it("clears previously loaded Band 1 capacity on same-scope SSE HTTP 404 while retaining it on network errors", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-12-13T10:00:00.000Z"));
    vi.stubGlobal("EventSource", StubEventSource);

    let conwipCalls = 0;

    stubDynamicKpisFetch((url) => {
      if (url.pathname === "/v1/kpis/summary") {
        return Response.json(makeKpisSummary());
      }
      if (url.pathname === "/v1/kpis/conwip") {
        conwipCalls += 1;
        if (conwipCalls === 1) {
          return new Response("{}", { status: 404 });
        }
        if (conwipCalls === 3) {
          return Promise.reject(new Error("network down"));
        }
        return Response.json(
          makeConwipCapacity({ active_conwip: 5, in_flight_count: 4 }),
        );
      }
      if (url.pathname === "/v1/kpis/throughput") {
        return new Response(JSON.stringify(makeThroughputSeries()), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }
      if (url.pathname === "/v1/reviews/effectiveness") {
        return new Response(JSON.stringify(makeReviewsEffectiveness()), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }
      if (url.pathname === "/v1/baselines/ci") {
        return new Response(JSON.stringify(makeCiBaselines()), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }
      return new Response("{}", { status: 404 });
    });

    render(
      <MemoryRouter initialEntries={["/kpis"]}>
        <App />
      </MemoryRouter>,
    );

    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });

    expect(screen.getByTestId("conwip-aggregate")).toHaveTextContent("4 / 8");
    expect(screen.getByTestId("kpi-merged-prs")).toHaveTextContent("12");

    // 1. Same-scope SSE refresh returns HTTP 404 -> prior Band 1 capacity MUST be cleared.
    await act(async () => {
      StubEventSource.instances[0]!.emitNamedEvent(
        SSE_EVENT_FLEET_UPDATED,
        { agent: makeFleet().agents[0]! },
        "60",
      );
      await vi.advanceTimersByTimeAsync(2_000);
    });

    expect(screen.queryByTestId("conwip-capacity-bar")).not.toBeInTheDocument();
    expect(screen.queryByTestId("conwip-aggregate")).not.toBeInTheDocument();
    expect(
      screen.queryByText("Live floor capacity refresh failed"),
    ).not.toBeInTheDocument();
    expect(
      screen.getByText("Unable to load live floor capacity"),
    ).toBeInTheDocument();
    expect(screen.getByText(/HTTP 404/)).toBeInTheDocument();
    // Band 2-3 windowed metrics remain undisturbed by Band 1 SSE refresh.
    expect(screen.getByTestId("kpi-merged-prs")).toHaveTextContent("12");

    // 2. Clicking Retry recovers Band 1 cleanly.
    await act(async () => {
      fireEvent.click(
        within(screen.getByTestId("kpis-band-1")).getByRole("button", {
          name: "Retry",
        }),
      );
      await vi.advanceTimersByTimeAsync(0);
    });

    expect(screen.getByTestId("conwip-aggregate")).toHaveTextContent("5 / 8");
    expect(
      screen.queryByText("Unable to load live floor capacity"),
    ).not.toBeInTheDocument();

    // 3. Same-scope SSE network failure retains previous capacity alongside inline notice.
    await act(async () => {
      StubEventSource.instances[0]!.emitNamedEvent(
        SSE_EVENT_FLEET_UPDATED,
        { agent: makeFleet().agents[0]! },
        "61",
      );
      await vi.advanceTimersByTimeAsync(2_000);
    });

    expect(screen.getByTestId("conwip-aggregate")).toHaveTextContent("5 / 8");
    expect(
      screen.getByText(/Unable to reach \/v1\/kpis\/conwip/),
    ).toBeInTheDocument();
    expect(
      screen.getByText("Live floor capacity refresh failed"),
    ).toBeInTheDocument();
  });

  it("clears previously loaded Band 1 capacity and Band 2-3 KPI summary when a same-scope full refresh returns HTTP 404", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-12-13T10:00:00.000Z"));
    vi.stubGlobal("EventSource", undefined);

    let kpisSummaryCalls = 0;

    stubDynamicKpisFetch((url) => {
      if (url.pathname === "/v1/kpis/summary") {
        kpisSummaryCalls += 1;
        if (kpisSummaryCalls === 2) {
          return new Response("{}", { status: 404 });
        }
        return new Response(
          JSON.stringify(
            makeKpisSummary({
              merged_prs: kpisSummaryCalls >= 3 ? 19 : 12,
              conwip_capacity: makeConwipCapacity({
                active_conwip: kpisSummaryCalls >= 3 ? 6 : 4,
                in_flight_count: kpisSummaryCalls >= 3 ? 5 : 3,
                awaiting_human_merge_count: 1,
                max_active_backlog_items: 8,
              }),
            }),
          ),
          { status: 200, headers: { "Content-Type": "application/json" } },
        );
      }
      if (url.pathname === "/v1/kpis/throughput") {
        return new Response(JSON.stringify(makeThroughputSeries()), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }
      if (url.pathname === "/v1/reviews/effectiveness") {
        return new Response(JSON.stringify(makeReviewsEffectiveness()), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }
      if (url.pathname === "/v1/baselines/ci") {
        return new Response(JSON.stringify(makeCiBaselines()), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }
      return new Response("{}", { status: 404 });
    });

    render(
      <MemoryRouter initialEntries={["/kpis"]}>
        <App />
      </MemoryRouter>,
    );

    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });

    expect(screen.getByTestId("conwip-aggregate")).toHaveTextContent("4 / 8");
    expect(screen.getByTestId("kpi-merged-prs")).toHaveTextContent("12");

    // Same-scope 60s poll returns HTTP 404 -> both Band 1 capacity and Band 2-3 summary clear immediately.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(60_000);
    });

    expect(screen.queryByTestId("conwip-capacity-bar")).not.toBeInTheDocument();
    expect(screen.queryByTestId("kpi-merged-prs")).not.toBeInTheDocument();
    expect(
      screen.queryByText("Live floor capacity refresh failed"),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByText("KPI summary refresh failed"),
    ).not.toBeInTheDocument();
    expect(
      screen.getByText("Unable to load live floor capacity"),
    ).toBeInTheDocument();
    expect(
      screen.getByText("Unable to load engineering KPIs"),
    ).toBeInTheDocument();
    expect(screen.getAllByText(/HTTP 404/).length).toBeGreaterThanOrEqual(2);

    // Next 60s poll succeeds -> both Band 1 and Band 2-3 recover cleanly.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(60_000);
    });

    expect(screen.getByTestId("conwip-aggregate")).toHaveTextContent("6 / 8");
    expect(screen.getByTestId("kpi-merged-prs")).toHaveTextContent("19");
    expect(
      screen.queryByText("Unable to load live floor capacity"),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByText("Unable to load engineering KPIs"),
    ).not.toBeInTheDocument();
  });

  it("coalesces overlapping Band 1 refreshes during sustained SSE traffic and slow CONWIP responses so capacity updates before traffic stops", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-12-13T10:00:00.000Z"));
    vi.stubGlobal("EventSource", StubEventSource);

    let conwipCalls = 0;

    const { recordedUrls } = stubDynamicKpisFetch((url) => {
      if (url.pathname === "/v1/kpis/summary") {
        return Response.json(
          makeKpisSummary({ conwip_capacity: aggregateCapacity(2) }),
        );
      }
      if (url.pathname === "/v1/kpis/conwip") {
        conwipCalls += 1;
        const active = 4 + conwipCalls;
        // Delay live responses by 7s (> 5s max-wait bound).
        return new Promise<Response>((resolve) => {
          window.setTimeout(() => {
            resolve(Response.json(aggregateCapacity(active)));
          }, 7_000);
        });
      }
      if (url.pathname === "/v1/kpis/throughput") {
        return new Response(JSON.stringify(makeThroughputSeries()), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }
      if (url.pathname === "/v1/reviews/effectiveness") {
        return new Response(JSON.stringify(makeReviewsEffectiveness()), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }
      if (url.pathname === "/v1/baselines/ci") {
        return new Response(JSON.stringify(makeCiBaselines()), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }
      return new Response("{}", { status: 404 });
    });

    render(
      <MemoryRouter initialEntries={["/kpis"]}>
        <App />
      </MemoryRouter>,
    );

    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });

    expect(conwipCalls).toBe(0);
    expect(screen.getByTestId("conwip-aggregate")).toHaveTextContent("2 / 8");
    expect(screen.getByTestId("kpi-merged-prs")).toHaveTextContent("12");

    const stream = StubEventSource.instances[0]!;
    const emitHeartbeat = async (seq: number) => {
      await act(async () => {
        stream.emitNamedEvent(
          SSE_EVENT_FLEET_UPDATED,
          { agent: makeFleet().agents[seq % 2]! },
          String(100 + seq),
        );
        await vi.advanceTimersByTimeAsync(1_000);
      });
    };

    // t=0..5s: continuous 1s heartbeats trigger the first Band 1 refresh at the 5s max-wait bound.
    for (let sec = 0; sec < 5; sec += 1) {
      await emitHeartbeat(sec);
    }
    expect(conwipCalls).toBe(1);
    expect(screen.getByTestId("conwip-aggregate")).toHaveTextContent("2 / 8");

    // t=5..10s: the next max-wait fires while the first live read is still in flight.
    for (let sec = 5; sec < 10; sec += 1) {
      await emitHeartbeat(sec);
    }
    expect(conwipCalls).toBe(1);
    expect(screen.getByTestId("conwip-aggregate")).toHaveTextContent("2 / 8");

    // t=10..12s: the first result updates Band 1 and dispatches the coalesced read.
    await emitHeartbeat(10);
    await emitHeartbeat(11);
    expect(screen.getByTestId("conwip-aggregate")).toHaveTextContent("5 / 8");
    expect(conwipCalls).toBe(2);
    // Band 2-3 windowed metrics remain untouched by Band 1 refreshes.
    expect(screen.getByTestId("kpi-merged-prs")).toHaveTextContent("12");

    // t=12..19s: the t=17s max-wait does not invalidate the second read.
    for (let sec = 12; sec < 19; sec += 1) {
      await emitHeartbeat(sec);
    }
    expect(screen.getByTestId("conwip-aggregate")).toHaveTextContent("6 / 8");
    expect(conwipCalls).toBe(3);

    // Stop traffic at t=19s; the last read resolves at t=26s with no further fetches.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(7_000);
    });
    expect(screen.getByTestId("conwip-aggregate")).toHaveTextContent("7 / 8");
    expect(conwipCalls).toBe(3);

    await act(async () => {
      await vi.advanceTimersByTimeAsync(10_000);
    });
    expect(conwipCalls).toBe(3);
    expect(
      recordedUrls.filter((url) => url.pathname === "/v1/kpis/summary"),
    ).toHaveLength(1);
    expect(screen.getByTestId("kpi-merged-prs")).toHaveTextContent("12");
  });

  it("discards an in-flight slow Band 1 refresh and cancels its coalesced follow-up when scope changes", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-12-13T10:00:00.000Z"));
    vi.stubGlobal("EventSource", StubEventSource);

    let allReposSummaryCalls = 0;
    let conwipCalls = 0;
    let demoSummaryCalls = 0;
    let resolveStaleAllReposConwip: ((response: Response) => void) | null =
      null;

    stubDynamicKpisFetch((url) => {
      if (url.pathname === "/v1/kpis/summary") {
        const repo = url.searchParams.get("repo");
        if (repo === "octo/demo") {
          demoSummaryCalls += 1;
          return new Response(
            JSON.stringify(
              makeKpisSummary({
                conwip_capacity: makeConwipCapacity({
                  active_conwip: 1,
                  in_flight_count: 1,
                  awaiting_human_merge_count: 0,
                  escalated_count: 0,
                  max_active_backlog_items: 3,
                  repos_with_cap: 1,
                  repos_total: 1,
                  repos: [
                    {
                      repo: "octo/demo",
                      active_conwip: 1,
                      in_flight_count: 1,
                      awaiting_human_merge_count: 0,
                      escalated_count: 0,
                      max_active_backlog_items: 3,
                      cap_conflict: false,
                      over_capacity: false,
                    },
                  ],
                }),
              }),
            ),
            { status: 200, headers: { "Content-Type": "application/json" } },
          );
        }

        allReposSummaryCalls += 1;
        return Response.json(makeKpisSummary());
      }
      if (url.pathname === "/v1/kpis/conwip") {
        conwipCalls += 1;
        return new Promise<Response>((resolve) => {
          resolveStaleAllReposConwip = resolve;
        });
      }
      if (url.pathname === "/v1/kpis/throughput") {
        return new Response(JSON.stringify(makeThroughputSeries()), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }
      if (url.pathname === "/v1/reviews/effectiveness") {
        return new Response(JSON.stringify(makeReviewsEffectiveness()), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }
      if (url.pathname === "/v1/baselines/ci") {
        return new Response(JSON.stringify(makeCiBaselines()), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }
      return new Response("{}", { status: 404 });
    });

    render(
      <MemoryRouter initialEntries={["/kpis"]}>
        <App />
      </MemoryRouter>,
    );

    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(screen.getByTestId("conwip-aggregate")).toHaveTextContent("4 / 8");

    const stream = StubEventSource.instances[0]!;

    // Trigger an in-flight Band 1 refresh for All repositories, then queue a pending coalesced refresh.
    await act(async () => {
      stream.emitNamedEvent(
        SSE_EVENT_FLEET_UPDATED,
        { agent: makeFleet().agents[0]! },
        "200",
      );
      await vi.advanceTimersByTimeAsync(2_000);
    });
    expect(conwipCalls).toBe(1);
    expect(resolveStaleAllReposConwip).not.toBeNull();

    await act(async () => {
      stream.emitNamedEvent(
        SSE_EVENT_FLEET_UPDATED,
        { agent: makeFleet().agents[1]! },
        "201",
      );
      await vi.advanceTimersByTimeAsync(2_000);
    });
    // Coalesced while the first live read is still in flight.
    expect(conwipCalls).toBe(1);

    // Switch scope to octo/demo before the All-repos refresh resolves.
    const repoSelect = screen.getByRole("combobox", { name: "Repository" });
    await act(async () => {
      fireEvent.change(repoSelect, { target: { value: "octo/demo" } });
      await vi.advanceTimersByTimeAsync(0);
    });

    expect(demoSummaryCalls).toBe(1);
    expect(screen.getByTestId("conwip-repo-octo/demo")).toHaveTextContent(
      "1 / 3",
    );

    // Late resolution of the superseded All-repos refresh must be discarded and must not launch a follow-up.
    await act(async () => {
      resolveStaleAllReposConwip!(
        Response.json(
          makeConwipCapacity({ active_conwip: 7, in_flight_count: 6 }),
        ),
      );
      await vi.advanceTimersByTimeAsync(5_000);
    });

    expect(screen.getByTestId("conwip-repo-octo/demo")).toHaveTextContent(
      "1 / 3",
    );
    expect(screen.queryByTestId("conwip-aggregate")).not.toBeInTheDocument();
    expect(allReposSummaryCalls).toBe(1);
    expect(conwipCalls).toBe(1);
    expect(demoSummaryCalls).toBe(1);
  });

  it("renders Band 3 Quality, Cost & CI Health with window scope badges on Band 3 and ReviewEffectivenessPanel across 24h, 7d, 30d, and custom ranges", async () => {
    stubKpisFetch();

    const { container, unmount } = render(
      <MemoryRouter initialEntries={["/kpis"]}>
        <App streamStatus="live" />
      </MemoryRouter>,
    );

    const band2 = screen.getByTestId("kpis-band-2");
    const band3 = screen.getByTestId("kpis-band-3");
    expect(
      band2.compareDocumentPosition(band3) & Node.DOCUMENT_POSITION_FOLLOWING,
    ).toBeTruthy();

    expect(
      within(band3).getByRole("heading", { name: "Quality, Cost & CI Health" }),
    ).toBeInTheDocument();
    expect(within(band3).getByTestId("band3-window-badge")).toHaveTextContent(
      "Window · Last 24h",
    );

    // Band 3 wraps Escalations & AI Spend, Review Effectiveness, and Rolling CI Baselines.
    expect(
      await within(band3).findByRole("heading", {
        name: "Escalations & AI Spend",
      }),
    ).toBeInTheDocument();
    expect(
      within(band3).getByRole("heading", {
        name: "Review Effectiveness & Cross-Model Calibration",
      }),
    ).toBeInTheDocument();
    expect(
      within(band3).getByRole("heading", { name: "Rolling CI Baselines" }),
    ).toBeInTheDocument();

    // ReviewEffectivenessPanel header badge, subtitle, and table caption reflect the active 24h window.
    expect(
      within(band3).getByTestId("review-effectiveness-window-badge"),
    ).toHaveTextContent("Window · Last 24h");
    expect(within(band3).getByText(/review\.submitted/)).toBeInTheDocument();
    expect(
      await within(band3).findByRole("table", {
        name: "Peer review effectiveness grouped by author model and reviewer model (Window · Last 24h)",
      }),
    ).toBeInTheDocument();

    // Switching to 7d updates Band 3 badge, ReviewEffectivenessPanel badge, and table caption.
    fireEvent.click(screen.getByRole("button", { name: "7d" }));
    expect(within(band3).getByTestId("band3-window-badge")).toHaveTextContent(
      "Window · Last 7d",
    );
    expect(
      within(band3).getByTestId("review-effectiveness-window-badge"),
    ).toHaveTextContent("Window · Last 7d");
    expect(
      await within(band3).findByRole("table", {
        name: "Peer review effectiveness grouped by author model and reviewer model (Window · Last 7d)",
      }),
    ).toBeInTheDocument();

    // Switching to 30d updates both badges and caption.
    fireEvent.click(screen.getByRole("button", { name: "30d" }));
    expect(within(band3).getByTestId("band3-window-badge")).toHaveTextContent(
      "Window · Last 30d",
    );
    expect(
      within(band3).getByTestId("review-effectiveness-window-badge"),
    ).toHaveTextContent("Window · Last 30d");
    expect(
      await within(band3).findByRole("table", {
        name: "Peer review effectiveness grouped by author model and reviewer model (Window · Last 30d)",
      }),
    ).toBeInTheDocument();

    expect(container.querySelectorAll("[style]")).toHaveLength(0);
    unmount();

    // Custom time range renders "Window · Custom range" on Band 3 and ReviewEffectivenessPanel.
    const customRender = render(
      <MemoryRouter
        initialEntries={[
          "/kpis?from=2026-12-01T00:00:00Z&to=2026-12-10T00:00:00Z",
        ]}
      >
        <App streamStatus="live" />
      </MemoryRouter>,
    );

    const customBand3 = screen.getByTestId("kpis-band-3");
    expect(
      within(customBand3).getByTestId("band3-window-badge"),
    ).toHaveTextContent("Window · Custom range");
    expect(
      within(customBand3).getByTestId("review-effectiveness-window-badge"),
    ).toHaveTextContent("Window · Custom range");
    expect(
      await within(customBand3).findByRole("table", {
        name: "Peer review effectiveness grouped by author model and reviewer model (Window · Custom range)",
      }),
    ).toBeInTheDocument();
    expect(customRender.container.querySelectorAll("[style]")).toHaveLength(0);
  });

  it("clarifies zero-finding review disposition cells as n/a (No findings) while preserving percent counts and missing-disposition dashes", async () => {
    stubKpisFetch({
      reviews: {
        groups: [
          {
            author_model: "claude-sonnet-4.6",
            reviewer_model: "gpt-5.4",
            review_count: 14,
            blocking_findings: 6,
            non_blocking_findings: 4,
            fixed_count: 7,
            disputed_count: 2,
            deferred_count: 1,
            first_pass_approval_rate: 0.714,
            mean_rework_rounds: 0.36,
            review_queue_wait_ms: makeDist(420_000, {
              count: 14,
              p50_ms: 360_000,
              p90_ms: 900_000,
            }),
          },
          {
            author_model: "gpt-5.4",
            reviewer_model: "claude-opus-4.6",
            review_count: 13,
            blocking_findings: 0,
            non_blocking_findings: 0,
            fixed_count: 0,
            disputed_count: 0,
            deferred_count: 0,
            first_pass_approval_rate: 1.0,
            mean_rework_rounds: 0.0,
            review_queue_wait_ms: makeDist(240_000, {
              count: 13,
              p50_ms: 210_000,
              p90_ms: 480_000,
            }),
          },
          {
            author_model: "gemini-2.5-pro",
            reviewer_model: "gpt-5.4",
            review_count: 5,
            blocking_findings: 2,
            non_blocking_findings: 1,
            fixed_count: 0,
            disputed_count: 0,
            deferred_count: 0,
            first_pass_approval_rate: 0.4,
            mean_rework_rounds: 0.8,
            review_queue_wait_ms: makeDist(300_000, {
              count: 5,
              p50_ms: 280_000,
              p90_ms: 600_000,
            }),
          },
        ],
      },
    });

    const { container } = render(
      <MemoryRouter initialEntries={["/kpis"]}>
        <App streamStatus="live" />
      </MemoryRouter>,
    );

    const reviewTable = await screen.findByRole("table", {
      name: /Peer review effectiveness grouped by author model and reviewer model/,
    });
    const rows = within(reviewTable).getAllByRole("row");
    expect(rows).toHaveLength(4); // header + 3 sorted by review_count desc

    // Row 1 (14 reviews, 10 findings, 10 dispositions): preserves percent + count rendering.
    const withDispositionsCells = within(rows[1]!).getAllByRole("cell");
    expect(withDispositionsCells[0]).toHaveTextContent("claude-sonnet-4.6");
    expect(
      within(withDispositionsCells[2]!).getByText("10"),
    ).toBeInTheDocument();
    expect(
      within(withDispositionsCells[2]!).getByText("6B / 4NB"),
    ).toBeInTheDocument();
    expect(
      within(withDispositionsCells[3]!).getByText("70.0%"),
    ).toBeInTheDocument();
    expect(
      within(withDispositionsCells[3]!).getByText("7"),
    ).toBeInTheDocument();
    expect(
      within(withDispositionsCells[4]!).getByText("20.0%"),
    ).toBeInTheDocument();
    expect(
      within(withDispositionsCells[4]!).getByText("2"),
    ).toBeInTheDocument();
    expect(
      within(withDispositionsCells[5]!).getByText("10.0%"),
    ).toBeInTheDocument();
    expect(
      within(withDispositionsCells[5]!).getByText("1"),
    ).toBeInTheDocument();

    // Row 2 (13 clean reviews, 0 findings, 0 dispositions): renders n/a + No findings instead of — / 0.
    const zeroFindingsCells = within(rows[2]!).getAllByRole("cell");
    expect(zeroFindingsCells[0]).toHaveTextContent("gpt-5.4");
    expect(zeroFindingsCells[1]).toHaveTextContent("13");
    expect(within(zeroFindingsCells[2]!).getByText("0")).toBeInTheDocument();
    expect(
      within(zeroFindingsCells[2]!).getByText("0B / 0NB"),
    ).toBeInTheDocument();
    for (const [cellIndex, label] of [
      [3, "Fixed"],
      [4, "Disputed"],
      [5, "Deferred"],
    ] as const) {
      const cell = zeroFindingsCells[cellIndex]!;
      expect(within(cell).getByText("n/a")).toBeInTheDocument();
      expect(within(cell).getByText("No findings")).toBeInTheDocument();
      expect(cell.textContent).not.toContain("—");
      expect(
        within(cell).getByTitle(
          `${label}: not applicable because no findings were raised in this window`,
        ),
      ).toBeInTheDocument();
    }

    // Row 3 (5 reviews, 3 findings raised, 0 dispositions recorded): keeps — / 0 to distinguish missing dispositions.
    const missingDispositionsCells = within(rows[3]!).getAllByRole("cell");
    expect(missingDispositionsCells[0]).toHaveTextContent("gemini-2.5-pro");
    expect(
      within(missingDispositionsCells[2]!).getByText("3"),
    ).toBeInTheDocument();
    expect(
      within(missingDispositionsCells[2]!).getByText("2B / 1NB"),
    ).toBeInTheDocument();
    for (const cellIndex of [3, 4, 5] as const) {
      const cell = missingDispositionsCells[cellIndex]!;
      expect(within(cell).getByText("—")).toBeInTheDocument();
      expect(within(cell).getByText("0")).toBeInTheDocument();
      expect(cell.textContent).not.toContain("No findings");
    }

    expect(container.querySelectorAll("[style]")).toHaveLength(0);
  });
});
