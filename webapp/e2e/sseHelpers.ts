import crypto from "node:crypto";
import { expect } from "@playwright/test";
import type { APIRequestContext, Locator, Page } from "@playwright/test";

export interface TelemetryLogRecordPayload {
  readonly event_id: string;
  readonly telemetry_schema_version: 1;
  readonly ts: string;
  readonly level: "debug" | "info" | "warn" | "error";
  readonly event: string;
  readonly agent: string;
  readonly repo: string;
  readonly run_id: string;
  readonly workflow?: string;
  readonly stage?: string | null;
  readonly issue_number?: number | null;
  readonly issue_trace_id?: string | null;
  readonly pr_number?: number | null;
  readonly [key: string]: unknown;
}

export interface HeartbeatRecordOptions {
  readonly repo: string;
  readonly agent: string;
  readonly runId: string;
  readonly state?: "active" | "idle" | "draining";
  readonly stage?: string | null;
  readonly model?: string | null;
  readonly issueNumber?: number | null;
  readonly prNumber?: number | null;
  readonly activeIssueCount?: number;
  readonly ts?: string;
  readonly stageStartedAt?: string | null;
  readonly lastError?: string | null;
  readonly eventId?: string;
}

export interface TelemetryEventRecordOptions {
  readonly repo: string;
  readonly agent: string;
  readonly runId: string;
  readonly event: string;
  readonly level?: "debug" | "info" | "warn" | "error";
  readonly stage?: string | null;
  readonly issueNumber?: number | null;
  readonly prNumber?: number | null;
  readonly ts?: string;
  readonly eventId?: string;
  readonly fields?: Readonly<Record<string, unknown>>;
}

export interface CapturedSseFrame {
  readonly event: string | null;
  readonly id: string | null;
  readonly data: string;
}

export interface Deferred<T> {
  readonly promise: Promise<T>;
  readonly resolve: (value: T) => void;
  readonly reject: (reason?: unknown) => void;
}

export function createDeferred<T = void>(): Deferred<T> {
  let resolveFn!: (value: T) => void;
  let rejectFn!: (reason?: unknown) => void;
  const promise = new Promise<T>((resolve, reject) => {
    resolveFn = resolve;
    rejectFn = reject;
  });
  return { promise, resolve: resolveFn, reject: rejectFn };
}

export function uniqueToken(prefix: string): string {
  return `${prefix}-${crypto.randomUUID().slice(0, 8)}`;
}

export function makeSyntheticBotAgent(slugPrefix: string): string {
  return `octo-agent-${uniqueToken(slugPrefix)}[bot]`;
}

export function buildHeartbeatLogRecord(
  options: HeartbeatRecordOptions,
): TelemetryLogRecordPayload {
  const nowIso = options.ts ?? new Date().toISOString();
  const state = options.state ?? "active";
  const record: {
    event_id: string;
    telemetry_schema_version: 1;
    ts: string;
    level: "debug" | "info" | "warn" | "error";
    event: string;
    agent: string;
    repo: string;
    run_id: string;
    workflow?: string;
    stage?: string | null;
    issue_number?: number | null;
    issue_trace_id?: string | null;
    pr_number?: number | null;
    [key: string]: unknown;
  } = {
    event_id: options.eventId ?? uniqueToken("evt-hb"),
    telemetry_schema_version: 1,
    ts: nowIso,
    level: "info",
    event: "runner.heartbeat",
    agent: options.agent,
    repo: options.repo,
    run_id: options.runId,
    workflow: "feature_delivery",
    state,
    runner_version: "0.4.0",
    host_profile: {
      os: "linux",
      arch: "x86_64",
      cpu_count: 8,
      containerized: true,
    },
    active_issue_count:
      options.activeIssueCount ?? (state === "active" ? 1 : 0),
    polling_interval_seconds: 30,
    heartbeat_interval_seconds: 30,
  };

  if (options.stage !== undefined) {
    record.stage = options.stage;
  }
  if (state === "active") {
    record["stage_started_at"] = options.stageStartedAt ?? nowIso;
  }
  if (options.model !== undefined && options.model !== null) {
    record["model"] = options.model;
  }
  if (options.issueNumber !== undefined && options.issueNumber !== null) {
    record.issue_number = options.issueNumber;
    record.issue_trace_id = `trace-${options.repo.replace("/", "-")}-${options.issueNumber}`;
  }
  if (options.prNumber !== undefined && options.prNumber !== null) {
    record.pr_number = options.prNumber;
  }
  if (options.lastError !== undefined && options.lastError !== null) {
    record["last_error"] = options.lastError;
  }

  return record;
}

export function buildTelemetryLogRecord(
  options: TelemetryEventRecordOptions,
): TelemetryLogRecordPayload {
  const record: {
    event_id: string;
    telemetry_schema_version: 1;
    ts: string;
    level: "debug" | "info" | "warn" | "error";
    event: string;
    agent: string;
    repo: string;
    run_id: string;
    workflow?: string;
    stage?: string | null;
    issue_number?: number | null;
    issue_trace_id?: string | null;
    pr_number?: number | null;
    [key: string]: unknown;
  } = {
    ...(options.fields ?? {}),
    event_id: options.eventId ?? uniqueToken("evt"),
    telemetry_schema_version: 1,
    ts: options.ts ?? new Date().toISOString(),
    level: options.level ?? "info",
    event: options.event,
    agent: options.agent,
    repo: options.repo,
    run_id: options.runId,
    workflow: "feature_delivery",
  };

  if (options.stage !== undefined) {
    record.stage = options.stage;
  }
  if (options.issueNumber !== undefined && options.issueNumber !== null) {
    record.issue_number = options.issueNumber;
    record.issue_trace_id = `trace-${options.repo.replace("/", "-")}-${options.issueNumber}`;
  }
  if (options.prNumber !== undefined && options.prNumber !== null) {
    record.pr_number = options.prNumber;
  }

  return record;
}

interface IngestEventsResult {
  readonly accepted: number;
  readonly duplicates: number;
  readonly rejected: number;
}

function isIngestEventsResult(value: unknown): value is IngestEventsResult {
  if (typeof value !== "object" || value === null || Array.isArray(value)) {
    return false;
  }
  return (
    "accepted" in value &&
    typeof value.accepted === "number" &&
    "duplicates" in value &&
    typeof value.duplicates === "number" &&
    "rejected" in value &&
    typeof value.rejected === "number"
  );
}

export async function ingestEvents(
  request: APIRequestContext,
  events: ReadonlyArray<TelemetryLogRecordPayload>,
): Promise<void> {
  const response = await request.post("/v1/ingest/events", {
    data: { events },
  });
  expect(
    response.status(),
    `Expected HTTP 200 from POST /v1/ingest/events (got ${response.status()})`,
  ).toBe(200);
  const rawBody: unknown = await response.json();
  expect(
    isIngestEventsResult(rawBody),
    `Unexpected POST /v1/ingest/events payload: ${JSON.stringify(rawBody)}`,
  ).toBe(true);
  if (!isIngestEventsResult(rawBody)) {
    throw new Error("Unexpected POST /v1/ingest/events response shape");
  }
  expect(
    rawBody.rejected,
    `Expected zero rejected events in POST /v1/ingest/events response: ${JSON.stringify(rawBody)}`,
  ).toBe(0);
  expect(
    rawBody.accepted,
    `Expected all ${events.length} events accepted by POST /v1/ingest/events: ${JSON.stringify(rawBody)}`,
  ).toBe(events.length);
}

export function formatSsePayload(
  frames: ReadonlyArray<{
    readonly event?: string;
    readonly id?: string;
    readonly data: string;
  }>,
  options?: { readonly retryMs?: number },
): string {
  const chunks: Array<string> = [];
  if (options?.retryMs !== undefined) {
    chunks.push(`retry: ${options.retryMs}\n\n`);
  }
  for (const frame of frames) {
    const lines: Array<string> = [];
    if (frame.id !== undefined) {
      lines.push(`id: ${frame.id}`);
    }
    if (frame.event !== undefined) {
      lines.push(`event: ${frame.event}`);
    }
    for (const dataLine of frame.data.split("\n")) {
      lines.push(`data: ${dataLine}`);
    }
    chunks.push(`${lines.join("\n")}\n\n`);
  }
  return chunks.join("");
}

function parseSseBlock(block: string): CapturedSseFrame | null {
  let event: string | null = null;
  let id: string | null = null;
  const dataLines: Array<string> = [];
  for (const line of block.split("\n")) {
    if (line.length === 0 || line.startsWith(":")) {
      continue;
    }
    if (line.startsWith("event:")) {
      event = line.slice("event:".length).trim();
    } else if (line.startsWith("id:")) {
      id = line.slice("id:".length).trim();
    } else if (line.startsWith("data:")) {
      dataLines.push(line.slice("data:".length).trimStart());
    }
  }
  if (event === null && id === null && dataLines.length === 0) {
    return null;
  }
  return { event, id, data: dataLines.join("\n") };
}

/**
 * Opens a short-lived streaming SSE subscription against `fabrica-telemetry-api`,
 * runs `trigger` once the server has accepted the subscription, and returns the
 * first matching SSE frame (including its canonical store sequence `id`).
 */
export async function captureServerSseFrame(
  streamUrl: string,
  trigger: () => Promise<void>,
  predicate: (frame: CapturedSseFrame) => boolean,
  timeoutMs = 10_000,
): Promise<CapturedSseFrame> {
  const controller = new AbortController();
  const timeout = setTimeout(() => {
    controller.abort(
      new Error(`Timed out waiting for SSE frame (${timeoutMs}ms)`),
    );
  }, timeoutMs);

  try {
    const response = await fetch(streamUrl, {
      headers: { Accept: "text/event-stream" },
      signal: controller.signal,
    });
    expect(
      response.status,
      `Expected HTTP 200 opening SSE helper stream ${streamUrl}`,
    ).toBe(200);
    const body = response.body;
    if (body === null) {
      throw new Error(`Expected readable body from SSE stream ${streamUrl}`);
    }

    await trigger();

    const reader = body.getReader();
    const decoder = new TextDecoder();
    let buffer = "";

    while (true) {
      const { value, done } = await reader.read();
      if (done) {
        throw new Error(`SSE stream ${streamUrl} ended before matching frame`);
      }
      buffer += decoder
        .decode(value, { stream: true })
        .replaceAll("\r\n", "\n");

      let separatorIndex = buffer.indexOf("\n\n");
      while (separatorIndex !== -1) {
        const block = buffer.slice(0, separatorIndex);
        buffer = buffer.slice(separatorIndex + 2);
        const frame = parseSseBlock(block);
        if (frame !== null && predicate(frame)) {
          return frame;
        }
        separatorIndex = buffer.indexOf("\n\n");
      }
    }
  } finally {
    clearTimeout(timeout);
    controller.abort();
  }
}

export function getStreamStatusCluster(page: Page): Locator {
  return page.getByRole("status", {
    name: "Live stream and telemetry sync status",
  });
}

export interface SseLastEventIdCapture {
  readonly nextLastEventId: () => Promise<string>;
  readonly dispose: () => Promise<void>;
}

/**
 * Observes raw HTTP `Last-Event-ID` headers emitted on the wire by Chromium's
 * native `EventSource` for `/v1/stream/events` requests via CDP
 * `Network.requestWillBeSentExtraInfo` (Playwright's Fetch interception layer
 * does not surface `Last-Event-ID` on `route.request().headers()`).
 */
export async function captureSseLastEventIds(
  page: Page,
): Promise<SseLastEventIdCapture> {
  const cdp = await page.context().newCDPSession(page);
  await cdp.send("Network.enable");

  const sseRequestIds = new Set<string>();
  const pendingLastEventIds = new Map<string, string>();
  const bufferedIds: Array<string> = [];
  const waiters: Array<(value: string) => void> = [];

  const emitLastEventId = (value: string): void => {
    const waiter = waiters.shift();
    if (waiter !== undefined) {
      waiter(value);
    } else {
      bufferedIds.push(value);
    }
  };

  cdp.on("Network.requestWillBeSent", (event) => {
    if (!event.request.url.includes("/v1/stream/events")) {
      return;
    }
    sseRequestIds.add(event.requestId);
    const pending = pendingLastEventIds.get(event.requestId);
    if (pending !== undefined) {
      pendingLastEventIds.delete(event.requestId);
      emitLastEventId(pending);
    }
  });

  cdp.on("Network.requestWillBeSentExtraInfo", (event) => {
    const headerEntry = Object.entries(event.headers).find(
      ([name]) => name.toLowerCase() === "last-event-id",
    );
    const value = headerEntry?.[1];
    if (typeof value !== "string" || value.length === 0) {
      return;
    }
    if (sseRequestIds.has(event.requestId)) {
      emitLastEventId(value);
    } else {
      pendingLastEventIds.set(event.requestId, value);
    }
  });

  return {
    nextLastEventId: (): Promise<string> => {
      const existing = bufferedIds.shift();
      if (existing !== undefined) {
        return Promise.resolve(existing);
      }
      return new Promise<string>((resolve) => {
        waiters.push(resolve);
      });
    },
    dispose: async (): Promise<void> => {
      await cdp.detach();
    },
  };
}

declare global {
  interface Window {
    fabricaSseReloadMarker?: string;
  }
}

export async function markNoPageReloadSentinel(
  page: Page,
  token: string,
): Promise<void> {
  await page.evaluate((value) => {
    window.fabricaSseReloadMarker = value;
  }, token);
}

export async function assertNoPageReload(
  page: Page,
  token: string,
): Promise<void> {
  const actual = await page.evaluate(() => window.fabricaSseReloadMarker);
  expect(
    actual,
    "Expected incremental in-place UI updates without a full page reload",
  ).toBe(token);
}
