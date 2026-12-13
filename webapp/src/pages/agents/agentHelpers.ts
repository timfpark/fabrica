import type { components } from "../../api/client";

export type AgentRosterSummary = components["schemas"]["AgentRosterSummary"];
export type AgentActivityResponse =
  components["schemas"]["AgentActivityResponse"];
export type AgentActivityTotals = components["schemas"]["AgentActivityTotals"];
export type AgentRepoActivitySummary =
  components["schemas"]["AgentRepoActivitySummary"];
export type AgentIssueWorkItem = components["schemas"]["AgentIssueWorkItem"];
export type AgentIssueRole = components["schemas"]["AgentIssueRole"];
export type IssueLifecycleStatus =
  components["schemas"]["IssueLifecycleStatus"];
export type StoredTelemetryEvent =
  components["schemas"]["StoredTelemetryEvent"];
export type FleetAgentView = components["schemas"]["FleetAgentView"];
export type FleetAgentStatus = components["schemas"]["FleetAgentStatus"];
export type LogLevel = components["schemas"]["LogLevel"];

export type AgentParticipationRole = "author" | "reviewer" | "both";

export const DEFAULT_AGENT_EVENT_LIMIT = 50;

/**
 * Liveness roll-up precedence per ADR 0008 / Issue #148:
 * `active > stale > idle > unmonitored > offline`.
 */
export const ROSTER_STATUS_PRECEDENCE: ReadonlyArray<FleetAgentStatus> = [
  "active",
  "stale",
  "idle",
  "unmonitored",
  "offline",
];

const ROSTER_STATUS_RANK: Readonly<Record<FleetAgentStatus, number>> = {
  active: 0,
  stale: 1,
  idle: 2,
  unmonitored: 3,
  offline: 4,
};

const ISSUE_STATUS_LABELS: Readonly<Record<IssueLifecycleStatus, string>> = {
  open: "Open",
  in_progress: "In Progress",
  awaiting_review: "Awaiting Review",
  awaiting_human_merge: "Awaiting Human Merge",
  merged: "Merged",
  closed: "Closed",
  escalated: "Escalated",
};

const INTEGER_FORMATTER = new Intl.NumberFormat("en-US", {
  maximumFractionDigits: 0,
});

export function rollupFleetStatus(
  states: ReadonlyArray<FleetAgentView>,
  fallback: FleetAgentStatus = "offline",
): FleetAgentStatus {
  if (states.length === 0) {
    return fallback;
  }
  let best: FleetAgentStatus = "offline";
  let bestRank = ROSTER_STATUS_RANK[best];
  for (const state of states) {
    const rank = ROSTER_STATUS_RANK[state.status];
    if (rank < bestRank) {
      best = state.status;
      bestRank = rank;
    }
  }
  return best;
}

export function countRosterByStatus(
  agents: ReadonlyArray<AgentRosterSummary>,
): Record<FleetAgentStatus, number> {
  const counts: Record<FleetAgentStatus, number> = {
    active: 0,
    stale: 0,
    idle: 0,
    unmonitored: 0,
    offline: 0,
  };
  for (const agent of agents) {
    counts[agent.overall_status] += 1;
  }
  return counts;
}

export function sortAgentRoster(
  agents: ReadonlyArray<AgentRosterSummary>,
): ReadonlyArray<AgentRosterSummary> {
  return [...agents].sort((a, b) => {
    const statusDiff =
      ROSTER_STATUS_RANK[a.overall_status] -
      ROSTER_STATUS_RANK[b.overall_status];
    if (statusDiff !== 0) {
      return statusDiff;
    }
    if (b.active_issue_count !== a.active_issue_count) {
      return b.active_issue_count - a.active_issue_count;
    }
    return a.agent.localeCompare(b.agent);
  });
}

export function resolveParticipationRole(
  roles: ReadonlyArray<AgentIssueRole>,
): AgentParticipationRole {
  const hasAuthor = roles.includes("author");
  const hasReviewer = roles.includes("reviewer");
  if (hasAuthor && hasReviewer) {
    return "both";
  }
  if (hasReviewer) {
    return "reviewer";
  }
  return "author";
}

export function formatIssueLifecycleStatus(
  status: IssueLifecycleStatus,
): string {
  return ISSUE_STATUS_LABELS[status];
}

export function formatAiCredits(credits: number): string {
  if (!Number.isFinite(credits)) {
    return "0.00";
  }
  return credits.toFixed(2);
}

export function formatCount(value: number): string {
  if (!Number.isFinite(value)) {
    return "0";
  }
  return INTEGER_FORMATTER.format(value);
}

export function formatCompactTokens(tokens: number): string {
  if (!Number.isFinite(tokens) || tokens <= 0) {
    return "0";
  }
  if (tokens >= 1_000_000) {
    return `${(tokens / 1_000_000).toFixed(1)}M`;
  }
  if (tokens >= 1_000) {
    return `${(tokens / 1_000).toFixed(1)}k`;
  }
  return INTEGER_FORMATTER.format(tokens);
}

function isSameEvent(
  a: StoredTelemetryEvent,
  b: StoredTelemetryEvent,
): boolean {
  if (
    a.record.event_id.length > 0 &&
    b.record.event_id.length > 0 &&
    a.record.event_id === b.record.event_id
  ) {
    return true;
  }
  return a.seq === b.seq;
}

export function prependLiveAgentEvent(
  previous: ReadonlyArray<StoredTelemetryEvent>,
  incoming: StoredTelemetryEvent,
): ReadonlyArray<StoredTelemetryEvent> {
  if (previous.some((entry) => isSameEvent(entry, incoming))) {
    return previous;
  }
  return [incoming, ...previous];
}

export function appendPaginatedAgentEvents(
  previous: ReadonlyArray<StoredTelemetryEvent>,
  nextPage: ReadonlyArray<StoredTelemetryEvent>,
): ReadonlyArray<StoredTelemetryEvent> {
  if (nextPage.length === 0) {
    return previous;
  }
  const merged = previous.slice();
  for (const incoming of nextPage) {
    if (!merged.some((existing) => isSameEvent(existing, incoming))) {
      merged.push(incoming);
    }
  }
  return merged;
}
