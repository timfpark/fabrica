import {
  act,
  fireEvent,
  render,
  screen,
  waitFor,
} from "@testing-library/react";
import { MemoryRouter } from "react-router";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { components } from "../../api/client";
import { App } from "../../App";

type HealthResponse = components["schemas"]["HealthResponse"];
type FleetAgentsResponse = components["schemas"]["FleetAgentsResponse"];
type KpisSummaryResponse = components["schemas"]["KpisSummaryResponse"];
type LocksHealthResponse = components["schemas"]["LocksHealthResponse"];
type ReviewsEffectivenessResponse =
  components["schemas"]["ReviewsEffectivenessResponse"];
type CommandBaselinesResponse =
  components["schemas"]["CommandBaselinesResponse"];
type CiBaselinesResponse = components["schemas"]["CiBaselinesResponse"];
type DurationDistribution = components["schemas"]["DurationDistribution"];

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
    ],
  };
}

function makeKpisSummary(
  overrides: Partial<KpisSummaryResponse> = {},
): KpisSummaryResponse {
  return {
    merged_prs: 12,
    human_merged_prs: 3,
    active_conwip: 2,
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
      human_wait_ms: makeDist(300_000),
      unattributed_gap_ms: makeDist(60_000),
      rework_ms: makeDist(480_000, { count: 3 }),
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
    backlog_row_malformed_count: 0,
    backlog_prerequisite_anomaly_count: 0,
    ...overrides,
  };
}

function makeLocksHealth(
  overrides: Partial<LocksHealthResponse> = {},
): LocksHealthResponse {
  return {
    acquisitions: 40,
    contention_events: 5,
    contention_rate: 0.125,
    stale_locks_deleted: 1,
    acquire_exhausted_count: 2,
    conflict_retries: 3,
    lock_wait_ms: makeDist(850, {
      count: 40,
      p50_ms: 600,
      p90_ms: 1_500,
      p95_ms: 2_200,
    }),
    lock_hold_ms: makeDist(1_200, {
      count: 40,
      p50_ms: 950,
      p90_ms: 2_400,
      p95_ms: 3_100,
    }),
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

function makeCommandBaselines(
  overrides: Partial<CommandBaselinesResponse> = {},
): CommandBaselinesResponse {
  return {
    groups: [
      {
        repo: "timfpark/fabrica",
        command_fingerprint: "cmd:cargo-test",
        cache_state: "warm",
        host_profile_hash: "host:abc123def456",
        branch_context: "pr",
        distribution: makeDist(45_000, {
          count: 10,
          p50_ms: 42_000,
          p90_ms: 68_000,
        }),
        recent_samples: [
          {
            ts: "2026-12-12T12:00:00Z",
            duration_ms: 44_000,
            exit_code: 0,
            head_sha: "aaaa111",
          },
          {
            ts: "2026-12-12T11:00:00Z",
            duration_ms: 40_000,
            exit_code: 0,
            head_sha: "bbbb222",
          },
        ],
      },
      {
        repo: "timfpark/fabrica",
        command_fingerprint: "cmd:cargo-test",
        cache_state: "warm",
        host_profile_hash: "host:abc123def456",
        branch_context: "main",
        distribution: makeDist(40_000, {
          count: 6,
          p50_ms: 38_000,
          p90_ms: 55_000,
        }),
        recent_samples: [
          {
            ts: "2026-12-12T12:30:00Z",
            duration_ms: 38_000,
            exit_code: 0,
            merge_commit_sha: "cccc333",
          },
          {
            ts: "2026-12-12T10:30:00Z",
            duration_ms: 39_500,
            exit_code: 0,
            merge_commit_sha: "dddd444",
          },
        ],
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

interface FetchStubOptions {
  readonly kpis?: KpisSummaryResponse | number | Error;
  readonly locks?: LocksHealthResponse | number | Error;
  readonly reviews?: ReviewsEffectivenessResponse | number | Error;
  readonly commandBaselines?: CommandBaselinesResponse | number | Error;
  readonly ciBaselines?: CiBaselinesResponse | number | Error;
}

function stubKpisFetch(options: FetchStubOptions = {}) {
  const kpis = options.kpis ?? makeKpisSummary();
  const locks = options.locks ?? makeLocksHealth();
  const reviews = options.reviews ?? makeReviewsEffectiveness();
  const commandBaselines = options.commandBaselines ?? makeCommandBaselines();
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

      if (url.includes("/v1/kpis/summary")) {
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

      if (url.includes("/v1/locks/health")) {
        if (locks instanceof Error) {
          return Promise.reject(locks);
        }
        if (typeof locks === "number") {
          return Promise.resolve(new Response("{}", { status: locks }));
        }
        return Promise.resolve(
          new Response(JSON.stringify(locks), {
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

      if (url.includes("/v1/baselines/commands")) {
        if (commandBaselines instanceof Error) {
          return Promise.reject(commandBaselines);
        }
        if (typeof commandBaselines === "number") {
          return Promise.resolve(
            new Response("{}", { status: commandBaselines }),
          );
        }
        return Promise.resolve(
          new Response(JSON.stringify(commandBaselines), {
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

describe("KpisPage (/kpis)", () => {
  afterEach(() => {
    vi.useRealTimers();
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  it("renders all-repository KPIs, 7-bucket stacked bar, escalations, lock health, and AI spend with zero inline styles", async () => {
    const { recordedUrls } = stubKpisFetch();

    const { container } = render(
      <MemoryRouter initialEntries={["/kpis"]}>
        <App streamStatus="live" />
      </MemoryRouter>,
    );

    expect(
      screen.getByRole("heading", { name: "Engineering KPIs & Baselines" }),
    ).toBeInTheDocument();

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

    // 7-bucket stacked phase-wait SVG bar, sample scope, rework callout, and active/escalated work callout.
    expect(
      screen.getByRole("img", {
        name: /7-bucket additive mean phase-wait breakdown/,
      }),
    ).toBeInTheDocument();
    expect(screen.getByTestId("phase-wait-scope")).toHaveTextContent(
      /Per-issue means over 4 of 12 merged issues with reconciled phase telemetry \(8 pre-telemetry excluded to prevent zero-dilution\)/,
    );
    expect(screen.getByTestId("rework-callout")).toHaveTextContent("8m 00s");
    const activeCallout = screen.getByTestId("active-work-callout");
    expect(activeCallout).toHaveTextContent("30m 00s");
    expect(activeCallout).toHaveTextContent("11h 00m");
    expect(activeCallout).toHaveTextContent(
      /1 awaiting human merge, 1 escalated/,
    );

    // Escalations & AI Spend panel.
    expect(screen.getByText("ci_timeout")).toBeInTheDocument();
    expect(screen.getByText("needs-human")).toBeInTheDocument();
    expect(screen.getByText("1.54")).toBeInTheDocument();

    // Lock health metrics.
    expect(screen.getByText("12.5%")).toBeInTheDocument();
    expect(screen.getByText("600ms")).toBeInTheDocument();
    expect(screen.getByText("950ms")).toBeInTheDocument();

    // All-repo slice omits `repo` and `agent` from both endpoints.
    const kpisUrl = recordedUrls.find((url) =>
      url.includes("/v1/kpis/summary"),
    );
    const locksUrl = recordedUrls.find((url) =>
      url.includes("/v1/locks/health"),
    );
    expect(kpisUrl).toBeDefined();
    expect(locksUrl).toBeDefined();
    expect(kpisUrl).not.toContain("repo=");
    expect(kpisUrl).not.toContain("agent=");
    expect(locksUrl).not.toContain("repo=");
    expect(locksUrl).not.toContain("agent=");

    // Strict CSP: zero inline styles anywhere on the page.
    expect(container.querySelectorAll("[style]")).toHaveLength(0);
  });

  it("slices /v1/kpis/summary by repo and agent while keeping /v1/locks/health strictly repo-scoped", async () => {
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

    await waitFor(() => {
      expect(screen.getByTestId("lock-health-scope-note")).toHaveTextContent(
        /Lock health is repository-scoped and not sliced by agent \(octo-agent-alejandro\[bot\]\)/,
      );
    });

    const kpisUrl = recordedUrls.find((url) =>
      url.includes("/v1/kpis/summary"),
    );
    const locksUrl = recordedUrls.find((url) =>
      url.includes("/v1/locks/health"),
    );

    expect(kpisUrl).toContain("repo=timfpark%2Ffabrica");
    expect(kpisUrl).toContain("agent=octo-agent-alejandro%5Bbot%5D");
    expect(locksUrl).toContain("repo=timfpark%2Ffabrica");
    expect(locksUrl).not.toContain("agent=");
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

  it("renders partial error notice when /v1/locks/health fails while keeping KPI summary visible", async () => {
    stubKpisFetch({ locks: 500 });

    render(
      <MemoryRouter initialEntries={["/kpis"]}>
        <App streamStatus="live" />
      </MemoryRouter>,
    );

    await waitFor(() => {
      expect(screen.getByTestId("kpi-merged-prs")).toHaveTextContent("12");
    });

    expect(screen.getByText("Unable to load lock health")).toBeInTheDocument();
    expect(screen.getByText(/HTTP 500/)).toBeInTheDocument();
  });

  it("renders top-level error notice with working Retry when both endpoints fail", async () => {
    const { spy } = stubKpisFetch({
      kpis: new Error("kpis down"),
      locks: new Error("locks down"),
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

  it("clarifies when no active or escalated issues are in flight", async () => {
    stubKpisFetch({
      kpis: makeKpisSummary({
        merged_prs: 4,
        active_work: {
          issue_count: 0,
          in_progress_count: 0,
          awaiting_human_merge_count: 0,
          escalated_count: 0,
          total_active_agent_execution_ms: 0,
          total_human_wait_ms: 0,
        },
      }),
    });

    render(
      <MemoryRouter initialEntries={["/kpis"]}>
        <App streamStatus="live" />
      </MemoryRouter>,
    );

    await waitFor(() => {
      expect(screen.getByTestId("active-work-callout")).toHaveTextContent(
        /No active, awaiting-human-merge, or escalated issues are currently in flight/,
      );
    });
    expect(screen.getByTestId("phase-wait-scope")).toHaveTextContent(
      /Per-issue means over 4 merged issues with reconciled phase telemetry\./,
    );
  });

  it("renders Review Effectiveness calibration and Rolling Command & CI Baselines with SVG sparklines", async () => {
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

    // Rolling Command Baselines paired pre-merge PR vs post-merge main.
    expect(screen.getByText("cmd:cargo-test")).toBeInTheDocument();
    expect(screen.getByText("host:abc123def456")).toBeInTheDocument();
    expect(screen.getByText("warm")).toBeInTheDocument();
    expect(screen.getByText("42.0s / 1m 08s")).toBeInTheDocument();
    expect(screen.getByText("38.0s / 55.0s")).toBeInTheDocument();
    expect(screen.getByText("-4.0s")).toBeInTheDocument();

    // Rolling CI Baselines paired pre-merge PR vs post-merge main.
    expect(screen.getByText("rust-test")).toBeInTheDocument();
    expect(screen.getByText("ubuntu-latest")).toBeInTheDocument();
    expect(screen.getByText("1m 50s / 3m 00s")).toBeInTheDocument();
    expect(screen.getByText("2m 05s / 3m 10s")).toBeInTheDocument();
    expect(screen.getByText("+15.0s")).toBeInTheDocument();

    // Chronologically ordered SVG sparklines are rendered for PR and main series.
    expect(
      screen.getByRole("img", {
        name: /cmd:cargo-test \(warm, host:abc123def456\) pre-merge PR trend: 2 samples chronologically from 40\.0s to 44\.0s/,
      }),
    ).toBeInTheDocument();
    expect(
      screen.getByRole("img", {
        name: /rust-test \(ubuntu-latest\) post-merge main trend: 1 sample at 2m 05s/,
      }),
    ).toBeInTheDocument();

    // All-repo slice omits repo & agent query params on all three new endpoints.
    for (const endpoint of [
      "/v1/reviews/effectiveness",
      "/v1/baselines/commands",
      "/v1/baselines/ci",
    ]) {
      const url = recordedUrls.find((item) => item.includes(endpoint));
      expect(url).toBeDefined();
      expect(url).not.toContain("repo=");
      expect(url).not.toContain("agent=");
    }

    // Strict CSP invariant: zero inline styles anywhere on the page.
    expect(container.querySelectorAll("[style]")).toHaveLength(0);
  });

  it("slices Review Effectiveness and Command/CI Baselines by repo and agent", async () => {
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
    expect(await screen.findByText("cmd:cargo-test")).toBeInTheDocument();
    expect(await screen.findByText("rust-test")).toBeInTheDocument();

    for (const endpoint of [
      "/v1/reviews/effectiveness",
      "/v1/baselines/commands",
      "/v1/baselines/ci",
    ]) {
      const url = recordedUrls.find((item) => item.includes(endpoint));
      expect(url).toContain("repo=timfpark%2Ffabrica");
      expect(url).toContain("agent=octo-agent-alejandro%5Bbot%5D");
    }
  });

  it("isolates Review Effectiveness and Baselines empty/error states from core KPI failures", async () => {
    stubKpisFetch({
      kpis: 500,
      locks: 500,
      reviews: makeReviewsEffectiveness(),
      commandBaselines: 503,
      ciBaselines: { groups: [] },
    });

    render(
      <MemoryRouter initialEntries={["/kpis"]}>
        <App streamStatus="live" />
      </MemoryRouter>,
    );

    // Core KPI failure does not block Review Effectiveness or Baselines panels.
    expect(
      await screen.findByText("Unable to load engineering KPIs"),
    ).toBeInTheDocument();
    expect(await screen.findByText("claude-sonnet-4.6")).toBeInTheDocument();
    expect(
      await screen.findByText("Unable to load command baselines"),
    ).toBeInTheDocument();
    expect(screen.getByText(/HTTP 503/)).toBeInTheDocument();
    expect(
      await screen.findByText("No CI baselines recorded"),
    ).toBeInTheDocument();
  });

  it("renders untrusted model, command, host profile, and CI check names safely without raw HTML injection", async () => {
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
      commandBaselines: makeCommandBaselines({
        groups: [
          {
            ...makeCommandBaselines().groups[0]!,
            command_fingerprint: `${xss}-cmd`,
            host_profile_hash: `${xss}-host`,
          },
        ],
      }),
      ciBaselines: makeCiBaselines({
        groups: [
          {
            ...makeCiBaselines().groups[0]!,
            check_name: `${xss}-ci`,
            runner_label: `${xss}-runner`,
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
    expect(screen.getByText(`${xss}-cmd`)).toBeInTheDocument();
    expect(screen.getByText(`${xss}-host`)).toBeInTheDocument();
    expect(screen.getByText(`${xss}-ci`)).toBeInTheDocument();
    expect(screen.getByText(`${xss}-runner`)).toBeInTheDocument();

    expect(container.querySelectorAll("script")).toHaveLength(0);
    expect(container.querySelectorAll("img")).toHaveLength(0);
    expect(container.querySelectorAll("[style]")).toHaveLength(0);
  });

  it("recomputes rolling preset timeBounds across all KPIs and baseline panels on poll refresh", async () => {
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
      "/v1/kpis/summary",
      "/v1/locks/health",
      "/v1/reviews/effectiveness",
      "/v1/baselines/commands",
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
  });

  it("keeps explicit custom timeBounds fixed across all KPIs and baseline panels on poll refresh", async () => {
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
      "/v1/kpis/summary",
      "/v1/locks/health",
      "/v1/reviews/effectiveness",
      "/v1/baselines/commands",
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
});
