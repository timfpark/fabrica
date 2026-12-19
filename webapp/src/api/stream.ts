import type { components } from "./generated/schema";

export type FleetUpdatedEvent = components["schemas"]["FleetUpdatedEvent"];
export type LifecycleUpdatedEvent =
  components["schemas"]["LifecycleUpdatedEvent"];
export type TelemetryStreamEvent =
  components["schemas"]["TelemetryStreamEvent"];
export type StreamHeartbeatEvent =
  components["schemas"]["StreamHeartbeatEvent"];
export type StreamResyncRequiredEvent =
  components["schemas"]["StreamResyncRequiredEvent"];

export type StreamTopic = "fleet" | "lifecycle" | "events";

export const DEFAULT_STREAM_TOPICS: ReadonlyArray<StreamTopic> = [
  "fleet",
  "lifecycle",
  "events",
];

export type StreamConnectionStatus =
  "live" | "reconnecting" | "polling" | "offline";

export type HydrationReason =
  | "initial"
  | "scope_change"
  | "reconnect"
  | "resync_required"
  | "watchdog_timeout"
  | "poll"
  | "visibility_resume"
  | "manual_retry";

export const SSE_EVENT_FLEET_UPDATED = "fleet.updated";
export const SSE_EVENT_LIFECYCLE_UPDATED = "lifecycle.updated";
export const SSE_EVENT_TELEMETRY_EVENT = "telemetry.event";
export const SSE_EVENT_STREAM_HEARTBEAT = "stream.heartbeat";
export const SSE_EVENT_STREAM_RESYNC_REQUIRED = "stream.resync_required";

export const ISSUE_COMPLETION_EVENTS: ReadonlySet<string> = new Set([
  "issue.completed",
  "issue.completed_reconciled",
]);

export const NAMED_SSE_EVENTS = [
  SSE_EVENT_FLEET_UPDATED,
  SSE_EVENT_LIFECYCLE_UPDATED,
  SSE_EVENT_TELEMETRY_EVENT,
  SSE_EVENT_STREAM_HEARTBEAT,
  SSE_EVENT_STREAM_RESYNC_REQUIRED,
] as const;

export type NamedSseEventType = (typeof NAMED_SSE_EVENTS)[number];

export type TelemetryStreamFrame =
  | {
      readonly type: typeof SSE_EVENT_FLEET_UPDATED;
      readonly data: FleetUpdatedEvent;
      readonly eventId: string | null;
    }
  | {
      readonly type: typeof SSE_EVENT_LIFECYCLE_UPDATED;
      readonly data: LifecycleUpdatedEvent;
      readonly eventId: string | null;
    }
  | {
      readonly type: typeof SSE_EVENT_TELEMETRY_EVENT;
      readonly data: TelemetryStreamEvent;
      readonly eventId: string | null;
    }
  | {
      readonly type: typeof SSE_EVENT_STREAM_HEARTBEAT;
      readonly data: StreamHeartbeatEvent;
      readonly eventId: string | null;
    }
  | {
      readonly type: typeof SSE_EVENT_STREAM_RESYNC_REQUIRED;
      readonly data: StreamResyncRequiredEvent;
      readonly eventId: string | null;
    };

export const KEEPALIVE_WATCHDOG_MS = 45_000;
export const BACKOFF_BASE_MS = 1_000;
export const BACKOFF_CAP_MS = 30_000;
export const MAX_CONSECUTIVE_SSE_FAILURES = 3;
export const FAST_POLL_INTERVAL_MS = 15_000;
export const SLOW_POLL_INTERVAL_MS = 60_000;
export const POLLING_SSE_RETRY_INTERVAL_MS = 5 * 60 * 1_000;
export const HIDDEN_REFRESH_THRESHOLD_MS = 60_000;

export const EVENT_SOURCE_CONNECTING = 0;
export const EVENT_SOURCE_OPEN = 1;
export const EVENT_SOURCE_CLOSED = 2;

export interface StreamScope {
  readonly topics?: ReadonlyArray<StreamTopic>;
  readonly repo?: string | null;
  readonly agent?: string | null;
}

export interface EventSourceLike {
  readonly readyState: number;
  addEventListener: (
    type: string,
    listener: EventListenerOrEventListenerObject,
  ) => void;
  removeEventListener: (
    type: string,
    listener: EventListenerOrEventListenerObject,
  ) => void;
  close: () => void;
}

export type EventSourceFactory = (url: string) => EventSourceLike;

export interface VisibilityDocumentLike {
  readonly visibilityState: DocumentVisibilityState;
  addEventListener: (type: "visibilitychange", listener: () => void) => void;
  removeEventListener: (type: "visibilitychange", listener: () => void) => void;
}

export interface LiveStreamControllerOptions {
  readonly scope: StreamScope;
  readonly pathname: string;
  readonly isActiveIssue?: boolean;
  readonly hydrate: (reason: HydrationReason) => void | Promise<void>;
  readonly onFrame?: (frame: TelemetryStreamFrame) => void;
  readonly onStatusChange?: (status: StreamConnectionStatus) => void;
  readonly onParseError?: (
    eventType: string,
    rawData: string,
    error: unknown,
  ) => void;
  readonly eventSourceFactory?: EventSourceFactory | null;
  readonly maxConsecutiveFailures?: number;
  readonly watchdogTimeoutMs?: number;
  readonly sseRetryIntervalMs?: number;
  readonly hiddenRefreshThresholdMs?: number;
  readonly random?: () => number;
  readonly now?: () => number;
  readonly documentTarget?: VisibilityDocumentLike | null;
}

export interface LiveStreamController {
  readonly start: () => void;
  readonly stop: () => void;
  readonly updateScope: (nextScope: StreamScope) => void;
  readonly updateRoute: (
    pathname: string,
    options?: { readonly isActiveIssue?: boolean },
  ) => void;
  readonly retry: () => void;
  readonly getStatus: () => StreamConnectionStatus;
  readonly getLastEventId: () => string | null;
  readonly getConsecutiveFailures: () => number;
}

const VALID_TOPICS = new Set<StreamTopic>(DEFAULT_STREAM_TOPICS);

function normalizeTopics(
  topics: ReadonlyArray<StreamTopic> | undefined,
): ReadonlyArray<StreamTopic> {
  if (topics === undefined || topics.length === 0) {
    return DEFAULT_STREAM_TOPICS;
  }
  const unique: StreamTopic[] = [];
  for (const topic of topics) {
    if (VALID_TOPICS.has(topic) && !unique.includes(topic)) {
      unique.push(topic);
    }
  }
  return unique.length > 0 ? unique : DEFAULT_STREAM_TOPICS;
}

function normalizeOptionalString(
  value: string | null | undefined,
): string | null {
  if (value === undefined || value === null) {
    return null;
  }
  const trimmed = value.trim();
  return trimmed.length > 0 ? trimmed : null;
}

/**
 * Builds the same-origin `/v1/stream/events` URL for native `EventSource`.
 * Never attaches authentication tokens or secrets as query parameters.
 */
export function buildStreamEventsUrl(scope: StreamScope = {}): string {
  const params = new URLSearchParams();
  const topics = normalizeTopics(scope.topics);
  params.set("topics", topics.join(","));

  const repo = normalizeOptionalString(scope.repo);
  if (repo !== null) {
    params.set("repo", repo);
  }

  const agent = normalizeOptionalString(scope.agent);
  if (agent !== null) {
    params.set("agent", agent);
  }

  return `/v1/stream/events?${params.toString()}`;
}

/**
 * Computes bounded exponential backoff with jitter:
 * base progression 1s -> 2s -> 4s -> 8s -> 16s -> 30s cap, jittered within [0.75 * base, base].
 */
export function computeReconnectBackoffMs(
  attempt: number,
  random: () => number = Math.random,
): number {
  const normalizedAttempt = Number.isFinite(attempt)
    ? Math.max(0, Math.floor(attempt))
    : 0;
  const uncapped = BACKOFF_BASE_MS * 2 ** Math.min(normalizedAttempt, 10);
  const base = Math.min(uncapped, BACKOFF_CAP_MS);
  const rawRand = random();
  const clampedRand = Number.isFinite(rawRand)
    ? Math.min(1, Math.max(0, rawRand))
    : 0.5;
  const jitterFactor = 0.75 + 0.25 * clampedRand;
  return Math.round(base * jitterFactor);
}

/**
 * Resolves the bounded REST polling interval per ADR 0008 Section 3:
 * - 15s on `/`, `/agents/:agent`, and active `/issues/:n`
 * - 60s on `/agents`, `/kpis`, `/issues`, and inactive issue views
 */
export function resolvePollingIntervalMs(
  pathname: string,
  options?: { readonly isActiveIssue?: boolean },
): number {
  const trimmed = pathname.trim();
  const normalized =
    trimmed.length > 1 && trimmed.endsWith("/")
      ? trimmed.slice(0, -1)
      : trimmed;

  if (normalized === "" || normalized === "/") {
    return FAST_POLL_INTERVAL_MS;
  }

  if (/^\/agents\/[^/]+$/.test(normalized)) {
    return FAST_POLL_INTERVAL_MS;
  }

  if (/^\/issues\/\d+$/.test(normalized)) {
    return options?.isActiveIssue === false
      ? SLOW_POLL_INTERVAL_MS
      : FAST_POLL_INTERVAL_MS;
  }

  return SLOW_POLL_INTERVAL_MS;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function isFleetUpdatedEvent(value: unknown): value is FleetUpdatedEvent {
  return (
    isRecord(value) &&
    isRecord(value["agent"]) &&
    typeof value["agent"]["repo"] === "string" &&
    typeof value["agent"]["agent"] === "string"
  );
}

function isLifecycleUpdatedEvent(
  value: unknown,
): value is LifecycleUpdatedEvent {
  return isRecord(value) && isRecord(value["lifecycle"]);
}

function isTelemetryStreamEvent(value: unknown): value is TelemetryStreamEvent {
  return (
    isRecord(value) &&
    typeof value["seq"] === "number" &&
    isRecord(value["record"])
  );
}

function isStreamHeartbeatEvent(value: unknown): value is StreamHeartbeatEvent {
  return isRecord(value) && typeof value["server_time"] === "string";
}

function isStreamResyncRequiredEvent(
  value: unknown,
): value is StreamResyncRequiredEvent {
  return (
    isRecord(value) &&
    typeof value["reason"] === "string" &&
    typeof value["replay_window"] === "number"
  );
}

function isMessageEvent(event: Event): event is MessageEvent<unknown> {
  return "data" in event && "lastEventId" in event;
}

/**
 * Decodes an SSE frame's JSON payload into a typed `TelemetryStreamFrame`.
 * Returns `null` when the payload is malformed or does not match the expected contract.
 */
export function parseStreamFrame(
  eventType: string,
  rawData: string,
  eventId: string | null = null,
): TelemetryStreamFrame | null {
  let parsed: unknown;
  try {
    parsed = JSON.parse(rawData);
  } catch {
    return null;
  }

  const normalizedId = eventId !== null && eventId.length > 0 ? eventId : null;

  switch (eventType) {
    case SSE_EVENT_FLEET_UPDATED: {
      if (!isFleetUpdatedEvent(parsed)) {
        return null;
      }
      return {
        type: SSE_EVENT_FLEET_UPDATED,
        data: parsed,
        eventId: normalizedId,
      };
    }
    case SSE_EVENT_LIFECYCLE_UPDATED: {
      if (!isLifecycleUpdatedEvent(parsed)) {
        return null;
      }
      return {
        type: SSE_EVENT_LIFECYCLE_UPDATED,
        data: parsed,
        eventId: normalizedId,
      };
    }
    case SSE_EVENT_TELEMETRY_EVENT: {
      if (!isTelemetryStreamEvent(parsed)) {
        return null;
      }
      return {
        type: SSE_EVENT_TELEMETRY_EVENT,
        data: parsed,
        eventId: normalizedId ?? String(parsed.seq),
      };
    }
    case SSE_EVENT_STREAM_HEARTBEAT: {
      if (!isStreamHeartbeatEvent(parsed)) {
        return null;
      }
      return {
        type: SSE_EVENT_STREAM_HEARTBEAT,
        data: parsed,
        eventId: normalizedId,
      };
    }
    case SSE_EVENT_STREAM_RESYNC_REQUIRED: {
      if (!isStreamResyncRequiredEvent(parsed)) {
        return null;
      }
      return {
        type: SSE_EVENT_STREAM_RESYNC_REQUIRED,
        data: parsed,
        eventId: normalizedId,
      };
    }
    default:
      return null;
  }
}

function defaultEventSourceFactory(): EventSourceFactory | null {
  if (typeof globalThis.EventSource === "function") {
    return (url: string) => new globalThis.EventSource(url);
  }
  return null;
}

function defaultVisibilityDocument(): VisibilityDocumentLike | null {
  if (typeof document !== "undefined") {
    return document;
  }
  return null;
}

function scopesEqual(a: StreamScope, b: StreamScope): boolean {
  const aTopics = normalizeTopics(a.topics);
  const bTopics = normalizeTopics(b.topics);
  if (aTopics.length !== bTopics.length) {
    return false;
  }
  for (let i = 0; i < aTopics.length; i += 1) {
    if (aTopics[i] !== bTopics[i]) {
      return false;
    }
  }
  return (
    normalizeOptionalString(a.repo) === normalizeOptionalString(b.repo) &&
    normalizeOptionalString(a.agent) === normalizeOptionalString(b.agent)
  );
}

/**
 * Stateful SSE + bounded-polling live-sync controller implementing ADR 0008 Section 3:
 * - Hydrate-then-stream on initial load and scope changes
 * - Native `Last-Event-ID` tracking & `stream.resync_required` snapshot recovery
 * - 45-second keep-alive watchdog
 * - Jittered exponential backoff (1s -> 30s cap) on closed stream errors
 * - Automatic degradation after 3 consecutive failures to route-aware polling (15s / 60s)
 *   with 5-minute periodic SSE retry and manual operator retry
 * - `document.visibilityState` background-tab throttling and >60s return refresh
 */
export function createLiveStreamController(
  options: LiveStreamControllerOptions,
): LiveStreamController {
  const eventSourceFactory =
    options.eventSourceFactory !== undefined
      ? options.eventSourceFactory
      : defaultEventSourceFactory();
  const maxConsecutiveFailures = Math.max(
    1,
    options.maxConsecutiveFailures ?? MAX_CONSECUTIVE_SSE_FAILURES,
  );
  const watchdogTimeoutMs = options.watchdogTimeoutMs ?? KEEPALIVE_WATCHDOG_MS;
  const sseRetryIntervalMs =
    options.sseRetryIntervalMs ?? POLLING_SSE_RETRY_INTERVAL_MS;
  const hiddenRefreshThresholdMs =
    options.hiddenRefreshThresholdMs ?? HIDDEN_REFRESH_THRESHOLD_MS;
  const random = options.random ?? Math.random;
  const now = options.now ?? Date.now;
  const documentTarget =
    options.documentTarget !== undefined
      ? options.documentTarget
      : defaultVisibilityDocument();

  let scope: StreamScope = { ...options.scope };
  let pathname = options.pathname;
  let isActiveIssue = options.isActiveIssue;

  let started = false;
  let stopped = false;
  let generation = 0;
  let status: StreamConnectionStatus = "reconnecting";
  let lastEventId: string | null = null;
  let activeSourceHasEventId = false;
  let pendingNativeReconnect = false;
  let consecutiveFailures = 0;
  let backoffAttempt = 0;
  let pollingEnteredAtMs: number | null = null;
  let hiddenSinceMs: number | null = null;

  let activeSource: EventSourceLike | null = null;
  let watchdogTimer: ReturnType<typeof setTimeout> | null = null;
  let backoffTimer: ReturnType<typeof setTimeout> | null = null;
  let pollTimer: ReturnType<typeof setTimeout> | null = null;
  let sseRetryTimer: ReturnType<typeof setTimeout> | null = null;

  function isTabHidden(): boolean {
    return documentTarget?.visibilityState === "hidden";
  }

  function setStatus(next: StreamConnectionStatus): void {
    if (status !== next) {
      status = next;
      options.onStatusChange?.(next);
    }
  }

  function clearWatchdogTimer(): void {
    if (watchdogTimer !== null) {
      clearTimeout(watchdogTimer);
      watchdogTimer = null;
    }
  }

  function clearBackoffTimer(): void {
    if (backoffTimer !== null) {
      clearTimeout(backoffTimer);
      backoffTimer = null;
    }
  }

  function clearPollTimer(): void {
    if (pollTimer !== null) {
      clearTimeout(pollTimer);
      pollTimer = null;
    }
  }

  function clearSseRetryTimer(): void {
    if (sseRetryTimer !== null) {
      clearTimeout(sseRetryTimer);
      sseRetryTimer = null;
    }
  }

  function closeActiveSource(): void {
    pendingNativeReconnect = false;
    activeSourceHasEventId = false;
    if (activeSource !== null) {
      const source = activeSource;
      activeSource = null;
      try {
        source.close();
      } catch {
        // Ignore close errors from mocked or already-closed EventSource instances.
      }
    }
  }

  function clearAllTimers(): void {
    clearWatchdogTimer();
    clearBackoffTimer();
    clearPollTimer();
    clearSseRetryTimer();
  }

  function runHydrate(reason: HydrationReason): Promise<void> {
    return Promise.resolve()
      .then(() => options.hydrate(reason))
      .catch(() => undefined);
  }

  function currentPollIntervalMs(): number {
    return resolvePollingIntervalMs(
      pathname,
      isActiveIssue !== undefined ? { isActiveIssue } : undefined,
    );
  }

  function schedulePollTick(gen: number): void {
    clearPollTimer();
    if (
      stopped ||
      gen !== generation ||
      status !== "polling" ||
      isTabHidden()
    ) {
      return;
    }
    const intervalMs = currentPollIntervalMs();
    pollTimer = setTimeout(() => {
      pollTimer = null;
      if (
        stopped ||
        gen !== generation ||
        status !== "polling" ||
        isTabHidden()
      ) {
        return;
      }
      void runHydrate("poll").then(() => {
        schedulePollTick(gen);
      });
    }, intervalMs);
  }

  function schedulePeriodicSseRetry(gen: number, delayMs: number): void {
    clearSseRetryTimer();
    if (
      stopped ||
      gen !== generation ||
      status !== "polling" ||
      eventSourceFactory === null ||
      isTabHidden()
    ) {
      return;
    }
    sseRetryTimer = setTimeout(
      () => {
        sseRetryTimer = null;
        if (
          stopped ||
          gen !== generation ||
          status !== "polling" ||
          isTabHidden()
        ) {
          return;
        }
        attemptSseFromPolling(gen);
      },
      Math.max(0, delayMs),
    );
  }

  function enterPollingMode(gen: number): void {
    if (stopped || gen !== generation) {
      return;
    }
    closeActiveSource();
    clearWatchdogTimer();
    clearBackoffTimer();
    pollingEnteredAtMs = now();
    setStatus("polling");
    schedulePollTick(gen);
    schedulePeriodicSseRetry(gen, sseRetryIntervalMs);
  }

  function attemptSseFromPolling(gen: number): void {
    if (stopped || gen !== generation) {
      return;
    }
    clearPollTimer();
    clearSseRetryTimer();
    pollingEnteredAtMs = null;
    // Allow a single failed probe from polling to return cleanly to polling.
    consecutiveFailures = maxConsecutiveFailures - 1;
    backoffAttempt = 0;
    hydrateAndConnect("reconnect");
  }

  function armWatchdog(gen: number): void {
    clearWatchdogTimer();
    if (stopped || gen !== generation || activeSource === null) {
      return;
    }
    watchdogTimer = setTimeout(() => {
      watchdogTimer = null;
      if (stopped || gen !== generation) {
        return;
      }
      closeActiveSource();
      consecutiveFailures += 1;
      if (consecutiveFailures >= maxConsecutiveFailures) {
        enterPollingMode(gen);
        return;
      }
      setStatus("reconnecting");
      hydrateAndConnect("watchdog_timeout");
    }, watchdogTimeoutMs);
  }

  function recordEventId(
    rawId: string | undefined | null,
    fromWire: boolean = false,
  ): void {
    if (typeof rawId === "string" && rawId.length > 0) {
      lastEventId = rawId;
      if (fromWire) {
        activeSourceHasEventId = true;
      }
    }
  }

  function connectEventSource(gen: number): void {
    if (stopped || gen !== generation) {
      return;
    }
    if (eventSourceFactory === null) {
      enterPollingMode(gen);
      return;
    }

    closeActiveSource();
    clearWatchdogTimer();
    clearBackoffTimer();

    const url = buildStreamEventsUrl(scope);
    let source: EventSourceLike;
    try {
      source = eventSourceFactory(url);
    } catch {
      handleConnectionFailure(gen, EVENT_SOURCE_CLOSED);
      return;
    }

    activeSource = source;

    const markConnectionHealthy = (): void => {
      consecutiveFailures = 0;
      backoffAttempt = 0;
      setStatus("live");
    };

    const handleOpen = (): void => {
      if (stopped || gen !== generation || activeSource !== source) {
        return;
      }
      const shouldHydrateOnNativeReconnect =
        pendingNativeReconnect && !activeSourceHasEventId;
      pendingNativeReconnect = false;
      setStatus("live");
      armWatchdog(gen);
      if (shouldHydrateOnNativeReconnect) {
        void runHydrate("reconnect");
      }
    };

    const handleNamedEvent = (eventType: NamedSseEventType) => {
      return (event: Event): void => {
        if (stopped || gen !== generation || activeSource !== source) {
          return;
        }
        armWatchdog(gen);

        if (!isMessageEvent(event)) {
          return;
        }
        const rawEventId =
          typeof event.lastEventId === "string" && event.lastEventId.length > 0
            ? event.lastEventId
            : null;
        recordEventId(rawEventId, true);

        const rawData = typeof event.data === "string" ? event.data : "";
        const frame = parseStreamFrame(eventType, rawData, rawEventId);
        if (frame === null) {
          options.onParseError?.(
            eventType,
            rawData,
            new Error(`Invalid ${eventType} SSE payload`),
          );
          return;
        }

        markConnectionHealthy();

        if (frame.eventId !== null) {
          recordEventId(frame.eventId);
        }

        options.onFrame?.(frame);

        if (frame.type === SSE_EVENT_STREAM_RESYNC_REQUIRED) {
          void runHydrate("resync_required");
        }
      };
    };

    const handleGenericMessage = (event: Event): void => {
      if (stopped || gen !== generation || activeSource !== source) {
        return;
      }
      markConnectionHealthy();
      armWatchdog(gen);
      if (isMessageEvent(event)) {
        recordEventId(event.lastEventId, true);
      }
    };

    const handleError = (): void => {
      if (stopped || gen !== generation || activeSource !== source) {
        return;
      }
      handleConnectionFailure(gen, source.readyState);
    };

    source.addEventListener("open", handleOpen);
    source.addEventListener("message", handleGenericMessage);
    source.addEventListener("error", handleError);
    for (const eventType of NAMED_SSE_EVENTS) {
      source.addEventListener(eventType, handleNamedEvent(eventType));
    }

    armWatchdog(gen);
  }

  function handleConnectionFailure(gen: number, readyState: number): void {
    if (stopped || gen !== generation) {
      return;
    }
    clearWatchdogTimer();
    consecutiveFailures += 1;

    if (consecutiveFailures >= maxConsecutiveFailures) {
      enterPollingMode(gen);
      return;
    }

    setStatus("reconnecting");

    if (readyState === EVENT_SOURCE_CONNECTING && activeSource !== null) {
      // Native EventSource is reconnecting automatically; if this source has not yet
      // received a wire event ID, the browser will omit Last-Event-ID and handleOpen
      // will hydrate on recovery.
      pendingNativeReconnect = true;
      armWatchdog(gen);
      return;
    }

    closeActiveSource();
    const delayMs = computeReconnectBackoffMs(backoffAttempt, random);
    backoffAttempt += 1;
    clearBackoffTimer();
    backoffTimer = setTimeout(() => {
      backoffTimer = null;
      if (stopped || gen !== generation) {
        return;
      }
      hydrateAndConnect("reconnect");
    }, delayMs);
  }

  function hydrateAndConnect(reason: HydrationReason): void {
    generation += 1;
    const gen = generation;
    closeActiveSource();
    clearAllTimers();
    pollingEnteredAtMs = null;

    if (eventSourceFactory === null) {
      setStatus("polling");
      void runHydrate(reason).then(() => {
        if (stopped || gen !== generation) {
          return;
        }
        enterPollingMode(gen);
      });
      return;
    }

    setStatus("reconnecting");
    void runHydrate(reason).then(() => {
      if (stopped || gen !== generation) {
        return;
      }
      connectEventSource(gen);
    });
  }

  const handleVisibilityChange = (): void => {
    if (stopped || !started) {
      return;
    }
    if (isTabHidden()) {
      if (hiddenSinceMs === null) {
        hiddenSinceMs = now();
      }
      clearPollTimer();
      clearSseRetryTimer();
      return;
    }

    const hiddenDurationMs =
      hiddenSinceMs !== null ? Math.max(0, now() - hiddenSinceMs) : 0;
    hiddenSinceMs = null;

    if (hiddenDurationMs > hiddenRefreshThresholdMs) {
      void runHydrate("visibility_resume");
    }

    if (status === "polling") {
      const gen = generation;
      if (
        eventSourceFactory !== null &&
        pollingEnteredAtMs !== null &&
        now() - pollingEnteredAtMs >= sseRetryIntervalMs
      ) {
        attemptSseFromPolling(gen);
        return;
      }
      schedulePollTick(gen);
      const remainingRetryMs =
        pollingEnteredAtMs !== null
          ? Math.max(0, sseRetryIntervalMs - (now() - pollingEnteredAtMs))
          : sseRetryIntervalMs;
      schedulePeriodicSseRetry(gen, remainingRetryMs);
    }
  };

  return {
    start(): void {
      if (started) {
        return;
      }
      started = true;
      stopped = false;
      if (isTabHidden()) {
        hiddenSinceMs = now();
      }
      documentTarget?.addEventListener(
        "visibilitychange",
        handleVisibilityChange,
      );
      hydrateAndConnect("initial");
    },

    stop(): void {
      if (stopped) {
        return;
      }
      stopped = true;
      generation += 1;
      closeActiveSource();
      clearAllTimers();
      documentTarget?.removeEventListener(
        "visibilitychange",
        handleVisibilityChange,
      );
    },

    updateScope(nextScope: StreamScope): void {
      if (scopesEqual(scope, nextScope)) {
        return;
      }
      scope = { ...nextScope };
      lastEventId = null;
      consecutiveFailures = 0;
      backoffAttempt = 0;
      if (!started || stopped) {
        return;
      }
      hydrateAndConnect("scope_change");
    },

    updateRoute(
      nextPathname: string,
      routeOptions?: { readonly isActiveIssue?: boolean },
    ): void {
      const prevInterval = currentPollIntervalMs();
      pathname = nextPathname;
      isActiveIssue = routeOptions?.isActiveIssue;
      const nextInterval = currentPollIntervalMs();

      if (
        started &&
        !stopped &&
        status === "polling" &&
        prevInterval !== nextInterval &&
        !isTabHidden()
      ) {
        schedulePollTick(generation);
      }
    },

    retry(): void {
      if (!started || stopped) {
        return;
      }
      consecutiveFailures = 0;
      backoffAttempt = 0;
      hydrateAndConnect("manual_retry");
    },

    getStatus(): StreamConnectionStatus {
      return status;
    },

    getLastEventId(): string | null {
      return lastEventId;
    },

    getConsecutiveFailures(): number {
      return consecutiveFailures;
    },
  };
}
