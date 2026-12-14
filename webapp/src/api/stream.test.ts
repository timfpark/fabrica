import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  buildStreamEventsUrl,
  computeReconnectBackoffMs,
  createLiveStreamController,
  EVENT_SOURCE_CLOSED,
  EVENT_SOURCE_CONNECTING,
  EVENT_SOURCE_OPEN,
  FAST_POLL_INTERVAL_MS,
  HIDDEN_REFRESH_THRESHOLD_MS,
  KEEPALIVE_WATCHDOG_MS,
  parseStreamFrame,
  POLLING_SSE_RETRY_INTERVAL_MS,
  resolvePollingIntervalMs,
  SLOW_POLL_INTERVAL_MS,
  SSE_EVENT_FLEET_UPDATED,
  SSE_EVENT_LIFECYCLE_UPDATED,
  SSE_EVENT_STREAM_HEARTBEAT,
  SSE_EVENT_STREAM_RESYNC_REQUIRED,
  SSE_EVENT_TELEMETRY_EVENT,
} from "./stream";
import type {
  EventSourceLike,
  HydrationReason,
  StreamConnectionStatus,
  TelemetryStreamFrame,
  VisibilityDocumentLike,
} from "./stream";

class MockEventSource implements EventSourceLike {
  readonly url: string;
  readyState: number = EVENT_SOURCE_CONNECTING;
  closed = false;
  private readonly listeners = new Map<
    string,
    Set<EventListenerOrEventListenerObject>
  >();

  constructor(url: string) {
    this.url = url;
  }

  addEventListener(
    type: string,
    listener: EventListenerOrEventListenerObject,
  ): void {
    const existing = this.listeners.get(type) ?? new Set();
    existing.add(listener);
    this.listeners.set(type, existing);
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

  emitError(nextReadyState: number = EVENT_SOURCE_CLOSED): void {
    this.readyState = nextReadyState;
    this.dispatch("error", new Event("error"));
  }

  emitNamedEvent(
    type: string,
    payload: unknown,
    lastEventId: string = "",
  ): void {
    const data =
      typeof payload === "string" ? payload : JSON.stringify(payload);
    const event = new MessageEvent(type, { data, lastEventId });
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

class MockVisibilityDocument implements VisibilityDocumentLike {
  visibilityState: DocumentVisibilityState = "visible";
  private readonly listeners = new Set<() => void>();

  addEventListener(_type: "visibilitychange", listener: () => void): void {
    this.listeners.add(listener);
  }

  removeEventListener(_type: "visibilitychange", listener: () => void): void {
    this.listeners.delete(listener);
  }

  setVisibility(next: DocumentVisibilityState): void {
    this.visibilityState = next;
    for (const listener of this.listeners) {
      listener();
    }
  }
}

async function flushMicrotasks(): Promise<void> {
  for (let i = 0; i < 6; i += 1) {
    await Promise.resolve();
  }
}

describe("stream URL, backoff, polling interval, and frame helpers", () => {
  it("builds same-origin /v1/stream/events URLs with topics and optional filters, never tokens", () => {
    expect(buildStreamEventsUrl()).toBe(
      "/v1/stream/events?topics=fleet%2Clifecycle%2Cevents",
    );

    const scoped = buildStreamEventsUrl({
      topics: ["fleet", "events"],
      repo: "timfpark/fabrica",
      agent: "octo-agent-alejandro[bot]",
    });
    expect(scoped).toBe(
      "/v1/stream/events?topics=fleet%2Cevents&repo=timfpark%2Ffabrica&agent=octo-agent-alejandro%5Bbot%5D",
    );
    expect(scoped).not.toMatch(/token|auth|secret|bearer/i);
  });

  it("computes bounded jittered exponential backoff (1s -> 2s -> 4s -> 8s -> 16s -> 30s cap)", () => {
    const maxJitter = () => 1;
    const minJitter = () => 0;

    expect(computeReconnectBackoffMs(0, maxJitter)).toBe(1_000);
    expect(computeReconnectBackoffMs(1, maxJitter)).toBe(2_000);
    expect(computeReconnectBackoffMs(2, maxJitter)).toBe(4_000);
    expect(computeReconnectBackoffMs(3, maxJitter)).toBe(8_000);
    expect(computeReconnectBackoffMs(4, maxJitter)).toBe(16_000);
    expect(computeReconnectBackoffMs(5, maxJitter)).toBe(30_000);
    expect(computeReconnectBackoffMs(8, maxJitter)).toBe(30_000);

    expect(computeReconnectBackoffMs(0, minJitter)).toBe(750);
    expect(computeReconnectBackoffMs(5, minJitter)).toBe(22_500);
  });

  it("resolves route-aware polling intervals (15s vs 60s)", () => {
    expect(resolvePollingIntervalMs("/")).toBe(FAST_POLL_INTERVAL_MS);
    expect(
      resolvePollingIntervalMs("/agents/octo-agent-alejandro%5Bbot%5D"),
    ).toBe(FAST_POLL_INTERVAL_MS);
    expect(resolvePollingIntervalMs("/issues/42")).toBe(FAST_POLL_INTERVAL_MS);
    expect(
      resolvePollingIntervalMs("/issues/42", { isActiveIssue: true }),
    ).toBe(FAST_POLL_INTERVAL_MS);
    expect(
      resolvePollingIntervalMs("/issues/42", { isActiveIssue: false }),
    ).toBe(SLOW_POLL_INTERVAL_MS);

    expect(resolvePollingIntervalMs("/agents")).toBe(SLOW_POLL_INTERVAL_MS);
    expect(resolvePollingIntervalMs("/kpis")).toBe(SLOW_POLL_INTERVAL_MS);
    expect(resolvePollingIntervalMs("/issues")).toBe(SLOW_POLL_INTERVAL_MS);
    expect(resolvePollingIntervalMs("/backlog")).toBe(SLOW_POLL_INTERVAL_MS);
  });

  it("decodes typed SSE frames and rejects malformed payloads safely", () => {
    const fleet = parseStreamFrame(
      SSE_EVENT_FLEET_UPDATED,
      JSON.stringify({
        agent: {
          repo: "timfpark/fabrica",
          agent: "octo-agent-alejandro[bot]",
          status: "active",
        },
      }),
      "10",
    );
    expect(fleet?.type).toBe(SSE_EVENT_FLEET_UPDATED);
    expect(fleet?.eventId).toBe("10");

    const lifecycle = parseStreamFrame(
      SSE_EVENT_LIFECYCLE_UPDATED,
      JSON.stringify({
        lifecycle: { repo: "timfpark/fabrica", issue_number: 7 },
      }),
      "11",
    );
    expect(lifecycle?.type).toBe(SSE_EVENT_LIFECYCLE_UPDATED);

    const telemetry = parseStreamFrame(
      SSE_EVENT_TELEMETRY_EVENT,
      JSON.stringify({ seq: 42, record: { event: "stage.started" } }),
      null,
    );
    expect(telemetry?.type).toBe(SSE_EVENT_TELEMETRY_EVENT);
    expect(telemetry?.eventId).toBe("42");

    const heartbeat = parseStreamFrame(
      SSE_EVENT_STREAM_HEARTBEAT,
      JSON.stringify({ server_time: "2026-12-13T00:00:00Z", last_seq: 42 }),
      null,
    );
    expect(heartbeat?.type).toBe(SSE_EVENT_STREAM_HEARTBEAT);

    const resync = parseStreamFrame(
      SSE_EVENT_STREAM_RESYNC_REQUIRED,
      JSON.stringify({
        reason: "replay_window_exceeded",
        last_event_id: 5,
        replay_window: 1000,
      }),
      "1006",
    );
    expect(resync?.type).toBe(SSE_EVENT_STREAM_RESYNC_REQUIRED);

    expect(parseStreamFrame(SSE_EVENT_FLEET_UPDATED, "{not-json")).toBeNull();
    expect(
      parseStreamFrame(
        SSE_EVENT_FLEET_UPDATED,
        JSON.stringify({ agent: "bad" }),
      ),
    ).toBeNull();
    expect(
      parseStreamFrame("unknown.event", JSON.stringify({ ok: true })),
    ).toBeNull();
  });
});

describe("createLiveStreamController", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-12-13T00:00:00Z"));
  });

  afterEach(() => {
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  it("enforces hydrate-then-stream on initial start and scope changes", async () => {
    const sources: MockEventSource[] = [];
    const hydrateReasons: HydrationReason[] = [];
    let resolveInitialHydrate: (() => void) | null = null;

    const controller = createLiveStreamController({
      scope: { repo: null, agent: null },
      pathname: "/",
      hydrate: (reason) => {
        hydrateReasons.push(reason);
        if (reason === "initial") {
          return new Promise<void>((resolve) => {
            resolveInitialHydrate = resolve;
          });
        }
        return Promise.resolve();
      },
      eventSourceFactory: (url) => {
        const es = new MockEventSource(url);
        sources.push(es);
        return es;
      },
      documentTarget: new MockVisibilityDocument(),
    });

    controller.start();
    await flushMicrotasks();

    expect(hydrateReasons).toEqual(["initial"]);
    expect(sources).toHaveLength(0);

    resolveInitialHydrate!();
    await flushMicrotasks();

    expect(sources).toHaveLength(1);
    expect(sources[0]?.url).toBe(
      "/v1/stream/events?topics=fleet%2Clifecycle%2Cevents",
    );

    sources[0]?.emitOpen();
    expect(controller.getStatus()).toBe("live");

    controller.updateScope({
      repo: "timfpark/fabrica",
      agent: "octo-agent-beatriz[bot]",
    });
    expect(sources[0]?.closed).toBe(true);
    await flushMicrotasks();

    expect(hydrateReasons).toEqual(["initial", "scope_change"]);
    expect(sources).toHaveLength(2);
    expect(sources[1]?.url).toBe(
      "/v1/stream/events?topics=fleet%2Clifecycle%2Cevents&repo=timfpark%2Ffabrica&agent=octo-agent-beatriz%5Bbot%5D",
    );

    controller.stop();
    expect(sources[1]?.closed).toBe(true);
  });

  it("tracks Last-Event-ID across transient disconnects and triggers snapshot refresh on stream.resync_required", async () => {
    const sources: MockEventSource[] = [];
    const hydrateReasons: HydrationReason[] = [];
    const frames: TelemetryStreamFrame[] = [];
    const statuses: StreamConnectionStatus[] = [];

    const controller = createLiveStreamController({
      scope: { repo: "timfpark/fabrica" },
      pathname: "/",
      hydrate: (reason) => {
        hydrateReasons.push(reason);
      },
      onFrame: (frame) => {
        frames.push(frame);
      },
      onStatusChange: (next) => {
        statuses.push(next);
      },
      eventSourceFactory: (url) => {
        const es = new MockEventSource(url);
        sources.push(es);
        return es;
      },
      documentTarget: new MockVisibilityDocument(),
    });

    controller.start();
    await flushMicrotasks();

    const es = sources[0]!;
    es.emitOpen();
    es.emitNamedEvent(
      SSE_EVENT_TELEMETRY_EVENT,
      { seq: 101, record: { event: "stage.started" } },
      "101",
    );
    expect(controller.getLastEventId()).toBe("101");
    expect(frames).toHaveLength(1);

    // Transient disconnect: native EventSource stays in CONNECTING to send Last-Event-ID.
    es.emitError(EVENT_SOURCE_CONNECTING);
    expect(es.closed).toBe(false);
    expect(controller.getStatus()).toBe("reconnecting");
    expect(controller.getLastEventId()).toBe("101");

    // Server accepts native reconnect and emits stream.resync_required.
    es.emitOpen();
    expect(controller.getStatus()).toBe("live");

    es.emitNamedEvent(
      SSE_EVENT_STREAM_RESYNC_REQUIRED,
      {
        reason: "replay_window_exceeded",
        last_event_id: 101,
        replay_window: 1000,
      },
      "1500",
    );
    await flushMicrotasks();

    expect(controller.getLastEventId()).toBe("1500");
    expect(hydrateReasons).toEqual(["initial", "resync_required"]);
    expect(es.closed).toBe(false);
    expect(statuses).toEqual(["live", "reconnecting", "live"]);

    controller.stop();
  });

  it("resets the 45s keep-alive watchdog on heartbeat and recovers with snapshot sync on 45s silence", async () => {
    const sources: MockEventSource[] = [];
    const hydrateReasons: HydrationReason[] = [];

    const controller = createLiveStreamController({
      scope: {},
      pathname: "/",
      hydrate: (reason) => {
        hydrateReasons.push(reason);
      },
      eventSourceFactory: (url) => {
        const es = new MockEventSource(url);
        sources.push(es);
        return es;
      },
      documentTarget: new MockVisibilityDocument(),
    });

    controller.start();
    await flushMicrotasks();
    sources[0]!.emitOpen();
    expect(controller.getStatus()).toBe("live");

    // Advance 30s and receive a heartbeat: watchdog must reset.
    await vi.advanceTimersByTimeAsync(30_000);
    sources[0]!.emitNamedEvent(SSE_EVENT_STREAM_HEARTBEAT, {
      server_time: "2026-12-13T00:00:30Z",
    });

    // Advance another 30s (60s total, 30s since heartbeat): still live.
    await vi.advanceTimersByTimeAsync(30_000);
    expect(controller.getStatus()).toBe("live");
    expect(sources).toHaveLength(1);

    // Advance remaining 15s (45s total silence): watchdog fires.
    await vi.advanceTimersByTimeAsync(KEEPALIVE_WATCHDOG_MS - 30_000);
    await flushMicrotasks();

    expect(sources[0]!.closed).toBe(true);
    expect(controller.getStatus()).toBe("reconnecting");
    expect(hydrateReasons).toEqual(["initial", "watchdog_timeout"]);
    expect(sources).toHaveLength(2);

    sources[1]!.emitOpen();
    expect(controller.getStatus()).toBe("live");

    controller.stop();
  });

  it("applies jittered exponential backoff capped at 30s on closed SSE failures", async () => {
    const sources: MockEventSource[] = [];

    const controller = createLiveStreamController({
      scope: {},
      pathname: "/",
      hydrate: () => undefined,
      maxConsecutiveFailures: 10,
      random: () => 1,
      eventSourceFactory: (url) => {
        const es = new MockEventSource(url);
        sources.push(es);
        return es;
      },
      documentTarget: new MockVisibilityDocument(),
    });

    controller.start();
    await flushMicrotasks();
    expect(sources).toHaveLength(1);

    const expectedDelays = [1_000, 2_000, 4_000, 8_000, 16_000, 30_000, 30_000];
    for (let i = 0; i < expectedDelays.length; i += 1) {
      const current = sources[sources.length - 1]!;
      current.emitError(EVENT_SOURCE_CLOSED);
      expect(controller.getStatus()).toBe("reconnecting");

      const delay = expectedDelays[i]!;
      await vi.advanceTimersByTimeAsync(delay - 1);
      expect(sources).toHaveLength(i + 1);

      await vi.advanceTimersByTimeAsync(1);
      expect(sources).toHaveLength(i + 2);
    }

    controller.stop();
  });

  it("degrades after 3 consecutive failures to route-aware polling (15s/60s) with 5-minute and manual SSE retry", async () => {
    const sources: MockEventSource[] = [];
    const hydrateReasons: HydrationReason[] = [];

    const controller = createLiveStreamController({
      scope: {},
      pathname: "/",
      hydrate: (reason) => {
        hydrateReasons.push(reason);
      },
      random: () => 1,
      eventSourceFactory: (url) => {
        const es = new MockEventSource(url);
        sources.push(es);
        return es;
      },
      documentTarget: new MockVisibilityDocument(),
    });

    controller.start();
    await flushMicrotasks();

    // Failure 1 -> 1s backoff
    sources[0]!.emitError(EVENT_SOURCE_CLOSED);
    await vi.advanceTimersByTimeAsync(1_000);
    expect(sources).toHaveLength(2);

    // Failure 2 -> 2s backoff
    sources[1]!.emitError(EVENT_SOURCE_CLOSED);
    await vi.advanceTimersByTimeAsync(2_000);
    expect(sources).toHaveLength(3);

    // Failure 3 -> degrades to Polling (15s on `/`)
    sources[2]!.emitError(EVENT_SOURCE_CLOSED);
    expect(controller.getStatus()).toBe("polling");
    expect(sources[2]!.closed).toBe(true);

    // Poll fires at 15s on `/`
    await vi.advanceTimersByTimeAsync(FAST_POLL_INTERVAL_MS);
    await flushMicrotasks();
    expect(hydrateReasons).toEqual([
      "initial",
      "reconnect",
      "reconnect",
      "poll",
    ]);

    // Navigate to `/kpis` -> poll interval switches to 60s
    controller.updateRoute("/kpis");
    await vi.advanceTimersByTimeAsync(FAST_POLL_INTERVAL_MS);
    await flushMicrotasks();
    expect(hydrateReasons).toEqual([
      "initial",
      "reconnect",
      "reconnect",
      "poll",
    ]);

    await vi.advanceTimersByTimeAsync(
      SLOW_POLL_INTERVAL_MS - FAST_POLL_INTERVAL_MS,
    );
    await flushMicrotasks();
    expect(hydrateReasons).toEqual([
      "initial",
      "reconnect",
      "reconnect",
      "poll",
      "poll",
    ]);

    // Advance remaining time to hit 5-minute periodic SSE retry (already elapsed 75s of 300s)
    await vi.advanceTimersByTimeAsync(
      POLLING_SSE_RETRY_INTERVAL_MS -
        FAST_POLL_INTERVAL_MS -
        SLOW_POLL_INTERVAL_MS,
    );
    await flushMicrotasks();
    expect(hydrateReasons[hydrateReasons.length - 1]).toBe("reconnect");
    expect(sources).toHaveLength(4);
    expect(controller.getStatus()).toBe("reconnecting");

    // If periodic retry fails, return cleanly to polling
    sources[3]!.emitError(EVENT_SOURCE_CLOSED);
    expect(controller.getStatus()).toBe("polling");

    // Manual operator retry triggers immediate hydrate-then-stream and recovers to Live
    controller.retry();
    await flushMicrotasks();
    expect(hydrateReasons[hydrateReasons.length - 1]).toBe("manual_retry");
    expect(sources).toHaveLength(5);

    sources[4]!.emitOpen();
    expect(controller.getStatus()).toBe("live");

    controller.stop();
  });

  it("pauses polling while document is hidden and triggers lightweight refresh when hidden >60s", async () => {
    const sources: MockEventSource[] = [];
    const hydrateReasons: HydrationReason[] = [];
    const doc = new MockVisibilityDocument();

    const controller = createLiveStreamController({
      scope: {},
      pathname: "/",
      hydrate: (reason) => {
        hydrateReasons.push(reason);
      },
      maxConsecutiveFailures: 1,
      eventSourceFactory: (url) => {
        const es = new MockEventSource(url);
        sources.push(es);
        return es;
      },
      documentTarget: doc,
    });

    controller.start();
    await flushMicrotasks();

    // Enter polling mode immediately
    sources[0]!.emitError(EVENT_SOURCE_CLOSED);
    expect(controller.getStatus()).toBe("polling");

    // Hide tab for 30s (<= 60s threshold): zero polls should fire while hidden, no extra refresh on return
    doc.setVisibility("hidden");
    await vi.advanceTimersByTimeAsync(30_000);
    expect(hydrateReasons).toEqual(["initial"]);

    doc.setVisibility("visible");
    await flushMicrotasks();
    expect(hydrateReasons).toEqual(["initial"]);

    // Hide tab for 61s (> 60s threshold): zero polls while hidden, lightweight refresh on return
    doc.setVisibility("hidden");
    await vi.advanceTimersByTimeAsync(HIDDEN_REFRESH_THRESHOLD_MS + 1_000);
    expect(hydrateReasons).toEqual(["initial"]);

    doc.setVisibility("visible");
    await flushMicrotasks();
    expect(hydrateReasons).toEqual(["initial", "visibility_resume"]);

    // Polling resumes normally at 15s while visible
    await vi.advanceTimersByTimeAsync(FAST_POLL_INTERVAL_MS);
    await flushMicrotasks();
    expect(hydrateReasons).toEqual(["initial", "visibility_resume", "poll"]);

    controller.stop();
  });

  it("hydrates state before opening a replacement EventSource after a CLOSED error backoff reconnect", async () => {
    const sources: MockEventSource[] = [];
    const hydrateReasons: HydrationReason[] = [];

    const controller = createLiveStreamController({
      scope: { repo: "timfpark/fabrica" },
      pathname: "/",
      hydrate: (reason) => {
        hydrateReasons.push(reason);
      },
      random: () => 1,
      eventSourceFactory: (url) => {
        const es = new MockEventSource(url);
        sources.push(es);
        return es;
      },
      documentTarget: new MockVisibilityDocument(),
    });

    controller.start();
    await flushMicrotasks();
    expect(sources).toHaveLength(1);

    sources[0]!.emitOpen();
    sources[0]!.emitNamedEvent(
      SSE_EVENT_TELEMETRY_EVENT,
      { seq: 50, record: { event: "stage.started" } },
      "50",
    );
    expect(controller.getLastEventId()).toBe("50");

    // CLOSED error destroys the EventSource; backoff reconnect must re-hydrate before opening a fresh one.
    sources[0]!.emitError(EVENT_SOURCE_CLOSED);
    expect(sources[0]!.closed).toBe(true);
    expect(controller.getStatus()).toBe("reconnecting");
    expect(hydrateReasons).toEqual(["initial"]);

    await vi.advanceTimersByTimeAsync(1_000);
    await flushMicrotasks();

    expect(hydrateReasons).toEqual(["initial", "reconnect"]);
    expect(sources).toHaveLength(2);

    controller.stop();
  });

  it("degrades to polling when open fires without any frames for three watchdog periods (buffering proxy)", async () => {
    const sources: MockEventSource[] = [];
    const hydrateReasons: HydrationReason[] = [];

    const controller = createLiveStreamController({
      scope: {},
      pathname: "/",
      hydrate: (reason) => {
        hydrateReasons.push(reason);
      },
      eventSourceFactory: (url) => {
        const es = new MockEventSource(url);
        sources.push(es);
        return es;
      },
      documentTarget: new MockVisibilityDocument(),
    });

    controller.start();
    await flushMicrotasks();
    expect(sources).toHaveLength(1);

    // Period 1: proxy forwards headers (open fires), but buffers all frames.
    sources[0]!.emitOpen();
    await vi.advanceTimersByTimeAsync(KEEPALIVE_WATCHDOG_MS);
    await flushMicrotasks();
    expect(controller.getConsecutiveFailures()).toBe(1);
    expect(controller.getStatus()).toBe("reconnecting");
    expect(sources).toHaveLength(2);

    // Period 2: open fires again without frames; consecutiveFailures must NOT reset.
    sources[1]!.emitOpen();
    expect(controller.getConsecutiveFailures()).toBe(1);
    await vi.advanceTimersByTimeAsync(KEEPALIVE_WATCHDOG_MS);
    await flushMicrotasks();
    expect(controller.getConsecutiveFailures()).toBe(2);
    expect(controller.getStatus()).toBe("reconnecting");
    expect(sources).toHaveLength(3);

    // Period 3: open fires again without frames; watchdog degrades to polling.
    sources[2]!.emitOpen();
    expect(controller.getConsecutiveFailures()).toBe(2);
    await vi.advanceTimersByTimeAsync(KEEPALIVE_WATCHDOG_MS);
    await flushMicrotasks();
    expect(controller.getConsecutiveFailures()).toBe(3);
    expect(controller.getStatus()).toBe("polling");
    expect(hydrateReasons).toEqual([
      "initial",
      "watchdog_timeout",
      "watchdog_timeout",
    ]);

    // Periodic 5-minute SSE probe also returns to polling if open fires without frames.
    await vi.advanceTimersByTimeAsync(POLLING_SSE_RETRY_INTERVAL_MS);
    await flushMicrotasks();
    expect(sources).toHaveLength(4);
    sources[3]!.emitOpen();
    expect(controller.getConsecutiveFailures()).toBe(2);
    await vi.advanceTimersByTimeAsync(KEEPALIVE_WATCHDOG_MS);
    await flushMicrotasks();
    expect(controller.getStatus()).toBe("polling");

    // Once a real frame arrives on a later probe, consecutiveFailures resets to 0.
    await vi.advanceTimersByTimeAsync(POLLING_SSE_RETRY_INTERVAL_MS);
    await flushMicrotasks();
    expect(sources).toHaveLength(5);
    sources[4]!.emitOpen();
    sources[4]!.emitNamedEvent(SSE_EVENT_STREAM_HEARTBEAT, {
      server_time: "2026-12-13T00:15:00Z",
    });
    expect(controller.getConsecutiveFailures()).toBe(0);
    expect(controller.getStatus()).toBe("live");

    controller.stop();
  });

  it("hydrates REST snapshot on native EVENT_SOURCE_CONNECTING reconnect when lastEventId is null", async () => {
    const sources: MockEventSource[] = [];
    const hydrateReasons: HydrationReason[] = [];
    const statuses: StreamConnectionStatus[] = [];

    const controller = createLiveStreamController({
      scope: { repo: "timfpark/fabrica" },
      pathname: "/",
      hydrate: (reason) => {
        hydrateReasons.push(reason);
      },
      onStatusChange: (next) => {
        statuses.push(next);
      },
      eventSourceFactory: (url) => {
        const es = new MockEventSource(url);
        sources.push(es);
        return es;
      },
      documentTarget: new MockVisibilityDocument(),
    });

    controller.start();
    await flushMicrotasks();

    const es = sources[0]!;
    es.emitOpen();
    expect(controller.getStatus()).toBe("live");
    expect(controller.getLastEventId()).toBeNull();
    expect(hydrateReasons).toEqual(["initial"]);

    // Transient disconnect before any id: frame arrives leaves EventSource in CONNECTING.
    es.emitError(EVENT_SOURCE_CONNECTING);
    expect(es.closed).toBe(false);
    expect(controller.getStatus()).toBe("reconnecting");
    expect(controller.getLastEventId()).toBeNull();
    expect(hydrateReasons).toEqual(["initial"]);

    // Native EventSource reconnects without Last-Event-ID; open must trigger REST hydration.
    es.emitOpen();
    await flushMicrotasks();
    expect(controller.getStatus()).toBe("live");
    expect(hydrateReasons).toEqual(["initial", "reconnect"]);
    expect(statuses).toEqual(["live", "reconnecting", "live"]);

    // Once a seeded watermark id ("0") arrives on heartbeat, a subsequent native reconnect
    // relies on Last-Event-ID replay/resync_required instead of firing duplicate reconnect hydration.
    es.emitNamedEvent(
      SSE_EVENT_STREAM_HEARTBEAT,
      { server_time: "2026-12-13T00:00:15Z", last_seq: 0 },
      "0",
    );
    expect(controller.getLastEventId()).toBe("0");

    es.emitError(EVENT_SOURCE_CONNECTING);
    expect(controller.getStatus()).toBe("reconnecting");
    es.emitOpen();
    await flushMicrotasks();
    expect(controller.getStatus()).toBe("live");
    expect(hydrateReasons).toEqual(["initial", "reconnect"]);

    // Changing scope clears lastEventId; a pre-ID native reconnect on the new stream hydrates again.
    controller.updateScope({ repo: "timfpark/other" });
    await flushMicrotasks();
    expect(controller.getLastEventId()).toBeNull();
    expect(hydrateReasons).toEqual(["initial", "reconnect", "scope_change"]);

    const nextEs = sources[1]!;
    nextEs.emitOpen();
    expect(hydrateReasons).toEqual(["initial", "reconnect", "scope_change"]);

    nextEs.emitError(EVENT_SOURCE_CONNECTING);
    nextEs.emitOpen();
    await flushMicrotasks();
    expect(controller.getStatus()).toBe("live");
    expect(hydrateReasons).toEqual([
      "initial",
      "reconnect",
      "scope_change",
      "reconnect",
    ]);

    controller.stop();
  });

  it("hydrates pre-ID native reconnects on a replacement EventSource even when a prior source received an ID", async () => {
    const sources: MockEventSource[] = [];
    const hydrateReasons: HydrationReason[] = [];

    const controller = createLiveStreamController({
      scope: { repo: "timfpark/fabrica" },
      pathname: "/",
      hydrate: (reason) => {
        hydrateReasons.push(reason);
      },
      random: () => 1,
      eventSourceFactory: (url) => {
        const es = new MockEventSource(url);
        sources.push(es);
        return es;
      },
      documentTarget: new MockVisibilityDocument(),
    });

    controller.start();
    await flushMicrotasks();

    // Source 1 receives a wire event ID.
    sources[0]!.emitOpen();
    sources[0]!.emitNamedEvent(
      SSE_EVENT_TELEMETRY_EVENT,
      { seq: 42, record: { event: "stage.started" } },
      "42",
    );
    expect(controller.getLastEventId()).toBe("42");

    // Watchdog timeout replaces source 1 with source 2; controller still holds "42",
    // but the new browser EventSource instance starts with an empty Last-Event-ID.
    await vi.advanceTimersByTimeAsync(KEEPALIVE_WATCHDOG_MS);
    await flushMicrotasks();
    expect(sources).toHaveLength(2);
    expect(controller.getLastEventId()).toBe("42");
    expect(hydrateReasons).toEqual(["initial", "watchdog_timeout"]);

    // Transient native reconnect on source 2 before any id: frame must hydrate.
    sources[1]!.emitOpen();
    sources[1]!.emitError(EVENT_SOURCE_CONNECTING);
    sources[1]!.emitOpen();
    await flushMicrotasks();
    expect(controller.getStatus()).toBe("live");
    expect(hydrateReasons).toEqual([
      "initial",
      "watchdog_timeout",
      "reconnect",
    ]);

    // A telemetry.event without a wire SSE id: does not give the browser a native Last-Event-ID.
    sources[1]!.emitNamedEvent(SSE_EVENT_TELEMETRY_EVENT, {
      seq: 43,
      record: { event: "stage.completed" },
    });
    expect(controller.getLastEventId()).toBe("43");
    sources[1]!.emitError(EVENT_SOURCE_CONNECTING);
    sources[1]!.emitOpen();
    await flushMicrotasks();
    expect(hydrateReasons).toEqual([
      "initial",
      "watchdog_timeout",
      "reconnect",
      "reconnect",
    ]);

    // Backoff reconnect after CLOSED creates source 3; pre-ID native reconnect on source 3 hydrates,
    // and once source 3 receives a wire id:, subsequent native reconnects skip duplicate hydration.
    sources[1]!.emitNamedEvent(
      SSE_EVENT_STREAM_HEARTBEAT,
      { server_time: "2026-12-13T00:00:50Z", last_seq: 43 },
      "43",
    );
    sources[1]!.emitError(EVENT_SOURCE_CLOSED);
    await vi.advanceTimersByTimeAsync(1_000);
    await flushMicrotasks();
    expect(sources).toHaveLength(3);
    expect(hydrateReasons).toEqual([
      "initial",
      "watchdog_timeout",
      "reconnect",
      "reconnect",
      "reconnect",
    ]);

    sources[2]!.emitOpen();
    sources[2]!.emitError(EVENT_SOURCE_CONNECTING);
    sources[2]!.emitOpen();
    await flushMicrotasks();
    expect(controller.getStatus()).toBe("live");
    expect(hydrateReasons).toEqual([
      "initial",
      "watchdog_timeout",
      "reconnect",
      "reconnect",
      "reconnect",
      "reconnect",
    ]);

    sources[2]!.emitNamedEvent(
      SSE_EVENT_STREAM_HEARTBEAT,
      { server_time: "2026-12-13T00:01:00Z", last_seq: 44 },
      "44",
    );
    sources[2]!.emitError(EVENT_SOURCE_CONNECTING);
    sources[2]!.emitOpen();
    await flushMicrotasks();
    expect(hydrateReasons).toEqual([
      "initial",
      "watchdog_timeout",
      "reconnect",
      "reconnect",
      "reconnect",
      "reconnect",
    ]);

    controller.stop();
  });
});
