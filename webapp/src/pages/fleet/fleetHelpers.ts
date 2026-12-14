import type { components } from "../../api/client";
import type { TelemetryStreamEvent } from "../../api/stream";

export type FleetAgentView = components["schemas"]["FleetAgentView"];
export type FleetAgentStatus = components["schemas"]["FleetAgentStatus"];
export type HostProfile = components["schemas"]["HostProfile"];
export type LogLevel = components["schemas"]["LogLevel"];

export const MAX_LIVE_TAIL_EVENTS = 100;
export const MAX_ERROR_DISPLAY_LENGTH = 200;

export const FLEET_STATUS_ORDER: ReadonlyArray<FleetAgentStatus> = [
  "active",
  "idle",
  "stale",
  "offline",
  "unmonitored",
];

export const LOG_LEVEL_OPTIONS: ReadonlyArray<LogLevel> = [
  "debug",
  "info",
  "warn",
  "error",
];

const STATUS_SORT_WEIGHT: Record<FleetAgentStatus, number> = {
  offline: 0,
  stale: 1,
  active: 2,
  idle: 3,
  unmonitored: 4,
};

const KNOWN_STAGE_LABELS: Readonly<Record<string, string>> = {
  selection: "Stage 1 · Selection",
  claiming: "Stage 1 · Claiming",
  readiness: "Stage 2 · Readiness",
  implementation: "Stage 3 · Implementation",
  review: "Stage 4 · Review",
  feedback: "Stage 5 · Feedback",
  ci_fix: "Stage 5 · CI Fix",
  conflict_resolution: "Stage 5 · Conflict Resolution",
  merge: "Stage 6 · Merge Gate",
  merge_gate: "Stage 6 · Merge Gate",
  followup: "Stage 7 · Follow-up",
  idle: "Idle",
  draining: "Draining",
};

export interface FleetScopeFilter {
  readonly repo: string | null;
  readonly agent: string | null;
}

export interface RecentEscalationEntry {
  readonly repo: string;
  readonly agent: string;
  readonly event: string;
}

export interface LiveTailFilterState {
  readonly repo: string;
  readonly agent: string;
  readonly stage: string;
  readonly level: string;
}

export const INITIAL_LIVE_TAIL_FILTERS: LiveTailFilterState = {
  repo: "",
  agent: "",
  stage: "",
  level: "",
};

export function fleetAgentKey(repo: string, agent: string): string {
  return `${repo}::${agent}`;
}

export function countByFleetStatus(
  agents: ReadonlyArray<FleetAgentView>,
): Record<FleetAgentStatus, number> {
  const counts: Record<FleetAgentStatus, number> = {
    active: 0,
    idle: 0,
    stale: 0,
    offline: 0,
    unmonitored: 0,
  };
  for (const agent of agents) {
    counts[agent.status] += 1;
  }
  return counts;
}

export function sortFleetAgents(
  agents: ReadonlyArray<FleetAgentView>,
): ReadonlyArray<FleetAgentView> {
  return [...agents].sort((a, b) => {
    const statusDiff =
      STATUS_SORT_WEIGHT[a.status] - STATUS_SORT_WEIGHT[b.status];
    if (statusDiff !== 0) {
      return statusDiff;
    }
    const repoDiff = a.repo.localeCompare(b.repo);
    if (repoDiff !== 0) {
      return repoDiff;
    }
    return a.agent.localeCompare(b.agent);
  });
}

export function matchesFleetScope(
  entry: Pick<FleetAgentView, "repo" | "agent">,
  scope: FleetScopeFilter,
): boolean {
  if (scope.repo !== null && entry.repo !== scope.repo) {
    return false;
  }
  if (scope.agent !== null && entry.agent !== scope.agent) {
    return false;
  }
  return true;
}

export function upsertFleetAgent(
  previous: ReadonlyArray<FleetAgentView>,
  updated: FleetAgentView,
  scope: FleetScopeFilter,
): ReadonlyArray<FleetAgentView> {
  if (!matchesFleetScope(updated, scope)) {
    return previous;
  }
  const idx = previous.findIndex(
    (entry) => entry.repo === updated.repo && entry.agent === updated.agent,
  );
  if (idx === -1) {
    return [...previous, updated];
  }
  const next = previous.slice();
  next[idx] = updated;
  return next;
}

export function formatStageLabel(
  stage: string | null | undefined,
  status?: FleetAgentStatus,
): string {
  if (stage !== undefined && stage !== null) {
    const trimmed = stage.trim();
    if (trimmed.length > 0) {
      const normalized = trimmed.toLowerCase();
      const known = KNOWN_STAGE_LABELS[normalized];
      if (known !== undefined) {
        return known;
      }
      return trimmed
        .split("_")
        .filter((part) => part.length > 0)
        .map((part) => part.charAt(0).toUpperCase() + part.slice(1))
        .join(" ");
    }
  }
  if (status === "idle") {
    return "Idle";
  }
  return "—";
}

export function formatHostProfile(profile: HostProfile): string {
  const env = profile.containerized ? "container" : "host";
  return `${profile.os}/${profile.arch} · ${env} (${profile.cpu_count} CPU)`;
}

export function truncateError(
  message: string,
  maxLength: number = MAX_ERROR_DISPLAY_LENGTH,
): string {
  const normalized = message.replace(/\s+/g, " ").trim();
  if (normalized.length <= maxLength) {
    return normalized;
  }
  return `${normalized.slice(0, Math.max(0, maxLength - 1))}…`;
}

export function appendLiveTailEvent(
  previous: ReadonlyArray<TelemetryStreamEvent>,
  incoming: TelemetryStreamEvent,
  maxEvents: number = MAX_LIVE_TAIL_EVENTS,
): ReadonlyArray<TelemetryStreamEvent> {
  const incomingId = incoming.record.event_id;
  const exists = previous.some(
    (entry) =>
      (incomingId.length > 0 && entry.record.event_id === incomingId) ||
      entry.seq === incoming.seq,
  );
  if (exists) {
    return previous;
  }
  const next = [incoming, ...previous];
  return next.length > maxEvents ? next.slice(0, maxEvents) : next;
}

export function filterLiveTailEvents(
  events: ReadonlyArray<TelemetryStreamEvent>,
  filters: LiveTailFilterState,
): ReadonlyArray<TelemetryStreamEvent> {
  return events.filter((entry) => {
    const { record } = entry;
    if (filters.repo.length > 0 && record.repo !== filters.repo) {
      return false;
    }
    if (filters.agent.length > 0 && record.agent !== filters.agent) {
      return false;
    }
    if (filters.stage.length > 0 && (record.stage ?? "") !== filters.stage) {
      return false;
    }
    if (filters.level.length > 0 && record.level !== filters.level) {
      return false;
    }
    return true;
  });
}

export function filterLiveTailEventsByScope(
  events: ReadonlyArray<TelemetryStreamEvent>,
  scope: FleetScopeFilter,
): ReadonlyArray<TelemetryStreamEvent> {
  if (scope.repo === null && scope.agent === null) {
    return events;
  }
  const filtered = events.filter((entry) =>
    matchesFleetScope(
      { repo: entry.record.repo, agent: entry.record.agent },
      scope,
    ),
  );
  return filtered.length === events.length ? events : filtered;
}

export function filterRecentEscalationsByScope(
  escalations: Readonly<Record<string, RecentEscalationEntry>>,
  scope: FleetScopeFilter,
): Readonly<Record<string, RecentEscalationEntry>> {
  if (scope.repo === null && scope.agent === null) {
    return escalations;
  }
  const next: Record<string, RecentEscalationEntry> = {};
  let removed = false;
  for (const [key, entry] of Object.entries(escalations)) {
    if (matchesFleetScope(entry, scope)) {
      next[key] = entry;
    } else {
      removed = true;
    }
  }
  return removed ? next : escalations;
}

export function reconcileLiveTailFilters(
  filters: LiveTailFilterState,
  scope: FleetScopeFilter,
  events: ReadonlyArray<TelemetryStreamEvent>,
): LiveTailFilterState {
  const inScopeEvents = filterLiveTailEventsByScope(events, scope);

  let nextRepo = filters.repo;
  if (
    nextRepo.length > 0 &&
    (scope.repo !== null ||
      !inScopeEvents.some((entry) => entry.record.repo === nextRepo))
  ) {
    nextRepo = "";
  }

  let nextAgent = filters.agent;
  if (
    nextAgent.length > 0 &&
    (scope.agent !== null ||
      !inScopeEvents.some((entry) => entry.record.agent === nextAgent))
  ) {
    nextAgent = "";
  }

  if (nextRepo === filters.repo && nextAgent === filters.agent) {
    return filters;
  }

  return {
    ...filters,
    repo: nextRepo,
    agent: nextAgent,
  };
}

export function isEscalationEvent(eventName: string): boolean {
  return eventName.toLowerCase().includes("escalat");
}
