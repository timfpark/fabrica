import type { components } from "../../api/client";
import { formatElapsedDuration } from "../../lib/format";
import { rollupFleetStatus } from "../agents/agentHelpers";

export type KpisSummaryResponse = components["schemas"]["KpisSummaryResponse"];
export type FleetAgentsResponse = components["schemas"]["FleetAgentsResponse"];
export type FleetAgentView = components["schemas"]["FleetAgentView"];
export type FleetAgentStatus = components["schemas"]["FleetAgentStatus"];
export type LocksHealthResponse = components["schemas"]["LocksHealthResponse"];
export type IssuesListResponse = components["schemas"]["IssuesListResponse"];
export type IssueLifecycleSummary =
  components["schemas"]["IssueLifecycleSummary"];
export type IssueLifecycleStatus =
  components["schemas"]["IssueLifecycleStatus"];

export const BACKLOG_QUEUE_STATUSES = [
  "in_progress",
  "awaiting_review",
  "awaiting_human_merge",
  "escalated",
] as const satisfies ReadonlyArray<IssueLifecycleStatus>;

export type BacklogQueueStatus = (typeof BACKLOG_QUEUE_STATUSES)[number];

export const BACKLOG_ISSUES_LIMIT_PER_STATUS = 50;
export const BACKLOG_ISSUES_MAX_PAGES_PER_STATUS = 4;
export const BACKLOG_ISSUES_MAX_ITEMS_PER_STATUS =
  BACKLOG_ISSUES_LIMIT_PER_STATUS * BACKLOG_ISSUES_MAX_PAGES_PER_STATUS;

export interface QueueTruncationState {
  readonly truncatedStatuses: ReadonlyArray<BacklogQueueStatus>;
  readonly isTruncated: boolean;
  readonly isInFlightTruncated: boolean;
  readonly isHumanHandoffTruncated: boolean;
}

export function summarizeQueueTruncation(
  truncatedStatuses: ReadonlyArray<BacklogQueueStatus>,
): QueueTruncationState {
  const unique = BACKLOG_QUEUE_STATUSES.filter((status) =>
    truncatedStatuses.includes(status),
  );
  const isInFlightTruncated = unique.some(
    (status) => status === "in_progress" || status === "awaiting_review",
  );
  const isHumanHandoffTruncated = unique.some(
    (status) => status === "awaiting_human_merge" || status === "escalated",
  );
  return {
    truncatedStatuses: unique,
    isTruncated: unique.length > 0,
    isInFlightTruncated,
    isHumanHandoffTruncated,
  };
}

const QUEUE_STATUS_SET = new Set<string>(BACKLOG_QUEUE_STATUSES);

const QUEUE_STATUS_PRIORITY: Readonly<Record<BacklogQueueStatus, number>> = {
  escalated: 0,
  awaiting_human_merge: 1,
  awaiting_review: 2,
  in_progress: 3,
};

export interface RepoConwipSummary {
  readonly repo: string;
  readonly activeAgentSlots: number;
  readonly inFlightIssues: number;
  readonly humanHandoffIssues: number;
  readonly totalQueueIssues: number;
  readonly activeAgents: number;
  readonly totalAgents: number;
}

export interface AgentActiveWorkItem {
  readonly repo: string;
  readonly issueNumber: number | null;
  readonly prNumber: number | null;
  readonly stage: string | null;
}

export interface AgentSlotBreakdown {
  readonly agent: string;
  readonly overallStatus: FleetAgentStatus;
  readonly activeSlots: number;
  readonly repos: ReadonlyArray<string>;
  readonly activeItems: ReadonlyArray<AgentActiveWorkItem>;
}

export interface IssueWaitInfo {
  readonly waitMs: number | null;
  readonly label: string;
  readonly anchorIso: string | null;
}

export function isBacklogQueueStatus(
  status: IssueLifecycleStatus,
): status is BacklogQueueStatus {
  return QUEUE_STATUS_SET.has(status);
}

function getIssueKey(
  issue: Pick<
    IssueLifecycleSummary,
    "issue_trace_id" | "repo" | "issue_number"
  >,
): string {
  if (issue.issue_trace_id.length > 0) {
    return issue.issue_trace_id;
  }
  return `${issue.repo}#${issue.issue_number}`;
}

export function sortQueueIssues(
  issues: ReadonlyArray<IssueLifecycleSummary>,
): ReadonlyArray<IssueLifecycleSummary> {
  return issues
    .filter((issue) => isBacklogQueueStatus(issue.status))
    .slice()
    .sort((a, b) => {
      const rankA = isBacklogQueueStatus(a.status)
        ? QUEUE_STATUS_PRIORITY[a.status]
        : 99;
      const rankB = isBacklogQueueStatus(b.status)
        ? QUEUE_STATUS_PRIORITY[b.status]
        : 99;
      if (rankA !== rankB) {
        return rankA - rankB;
      }

      const updatedA = Date.parse(a.updated_at);
      const updatedB = Date.parse(b.updated_at);
      const validA = !Number.isNaN(updatedA);
      const validB = !Number.isNaN(updatedB);
      if (validA && validB && updatedA !== updatedB) {
        return updatedA - updatedB;
      }

      const repoCmp = a.repo.localeCompare(b.repo);
      if (repoCmp !== 0) {
        return repoCmp;
      }
      return a.issue_number - b.issue_number;
    });
}

export function mergeQueueIssuePages(
  pages: ReadonlyArray<ReadonlyArray<IssueLifecycleSummary>>,
): ReadonlyArray<IssueLifecycleSummary> {
  const byKey = new Map<string, IssueLifecycleSummary>();
  for (const page of pages) {
    for (const issue of page) {
      if (!isBacklogQueueStatus(issue.status)) {
        continue;
      }
      const key = getIssueKey(issue);
      if (!byKey.has(key)) {
        byKey.set(key, issue);
      }
    }
  }
  return sortQueueIssues(Array.from(byKey.values()));
}

export function upsertQueueIssue(
  previous: ReadonlyArray<IssueLifecycleSummary>,
  incoming: IssueLifecycleSummary,
): ReadonlyArray<IssueLifecycleSummary> {
  const filtered = previous.filter(
    (item) =>
      !(
        item.repo === incoming.repo &&
        item.issue_number === incoming.issue_number
      ),
  );
  if (!isBacklogQueueStatus(incoming.status)) {
    return filtered;
  }
  return sortQueueIssues([...filtered, incoming]);
}

export function upsertFleetAgent(
  previous: ReadonlyArray<FleetAgentView>,
  incoming: FleetAgentView,
): ReadonlyArray<FleetAgentView> {
  const idx = previous.findIndex(
    (item) => item.repo === incoming.repo && item.agent === incoming.agent,
  );
  if (idx === -1) {
    return [...previous, incoming];
  }
  const next = previous.slice();
  next[idx] = incoming;
  return next;
}

export function groupConwipByRepository(
  fleetAgents: ReadonlyArray<FleetAgentView>,
  queueIssues: ReadonlyArray<IssueLifecycleSummary>,
): ReadonlyArray<RepoConwipSummary> {
  const map = new Map<
    string,
    {
      activeAgentSlots: number;
      inFlightIssues: number;
      humanHandoffIssues: number;
      activeAgents: number;
      totalAgents: number;
    }
  >();

  const ensureRepo = (repo: string) => {
    let entry = map.get(repo);
    if (entry === undefined) {
      entry = {
        activeAgentSlots: 0,
        inFlightIssues: 0,
        humanHandoffIssues: 0,
        activeAgents: 0,
        totalAgents: 0,
      };
      map.set(repo, entry);
    }
    return entry;
  };

  for (const agent of fleetAgents) {
    const entry = ensureRepo(agent.repo);
    const slots = Math.max(0, agent.active_issue_count);
    entry.activeAgentSlots += slots;
    entry.totalAgents += 1;
    if (slots > 0 || agent.status === "active") {
      entry.activeAgents += 1;
    }
  }

  for (const issue of queueIssues) {
    if (!isBacklogQueueStatus(issue.status)) {
      continue;
    }
    const entry = ensureRepo(issue.repo);
    if (issue.status === "in_progress" || issue.status === "awaiting_review") {
      entry.inFlightIssues += 1;
    } else {
      entry.humanHandoffIssues += 1;
    }
  }

  return Array.from(map.entries())
    .map(([repo, entry]) => ({
      repo,
      activeAgentSlots: entry.activeAgentSlots,
      inFlightIssues: entry.inFlightIssues,
      humanHandoffIssues: entry.humanHandoffIssues,
      totalQueueIssues: entry.inFlightIssues + entry.humanHandoffIssues,
      activeAgents: entry.activeAgents,
      totalAgents: entry.totalAgents,
    }))
    .sort((a, b) => {
      if (b.totalQueueIssues !== a.totalQueueIssues) {
        return b.totalQueueIssues - a.totalQueueIssues;
      }
      if (b.activeAgentSlots !== a.activeAgentSlots) {
        return b.activeAgentSlots - a.activeAgentSlots;
      }
      return a.repo.localeCompare(b.repo);
    });
}

export function buildAgentSlotBreakdown(
  fleetAgents: ReadonlyArray<FleetAgentView>,
): ReadonlyArray<AgentSlotBreakdown> {
  const byAgent = new Map<string, FleetAgentView[]>();
  for (const entry of fleetAgents) {
    const list = byAgent.get(entry.agent);
    if (list === undefined) {
      byAgent.set(entry.agent, [entry]);
    } else {
      list.push(entry);
    }
  }

  return Array.from(byAgent.entries())
    .map(([agent, entries]) => {
      let activeSlots = 0;
      const repoSet = new Set<string>();
      const activeItems: AgentActiveWorkItem[] = [];

      for (const entry of entries) {
        activeSlots += Math.max(0, entry.active_issue_count);
        repoSet.add(entry.repo);
        if (
          (entry.issue_number !== null && entry.issue_number !== undefined) ||
          (entry.pr_number !== null && entry.pr_number !== undefined)
        ) {
          activeItems.push({
            repo: entry.repo,
            issueNumber: entry.issue_number ?? null,
            prNumber: entry.pr_number ?? null,
            stage: entry.stage ?? null,
          });
        }
      }

      activeItems.sort((a, b) => {
        const repoCmp = a.repo.localeCompare(b.repo);
        if (repoCmp !== 0) {
          return repoCmp;
        }
        return (a.issueNumber ?? 0) - (b.issueNumber ?? 0);
      });

      return {
        agent,
        overallStatus: rollupFleetStatus(entries),
        activeSlots,
        repos: Array.from(repoSet).sort((a, b) => a.localeCompare(b)),
        activeItems,
      };
    })
    .sort((a, b) => {
      if (b.activeSlots !== a.activeSlots) {
        return b.activeSlots - a.activeSlots;
      }
      return a.agent.localeCompare(b.agent);
    });
}

export function sumActiveAgentSlots(
  fleetAgents: ReadonlyArray<FleetAgentView>,
): number {
  let total = 0;
  for (const agent of fleetAgents) {
    if (
      Number.isFinite(agent.active_issue_count) &&
      agent.active_issue_count > 0
    ) {
      total += agent.active_issue_count;
    }
  }
  return total;
}

function elapsedSinceIso(
  iso: string | null | undefined,
  nowMs: number,
): number | null {
  if (iso === null || iso === undefined || iso.trim().length === 0) {
    return null;
  }
  const parsed = Date.parse(iso);
  if (Number.isNaN(parsed)) {
    return null;
  }
  return Math.max(0, nowMs - parsed);
}

export function computeIssueWaitInfo(
  issue: IssueLifecycleSummary,
  nowMs: number = Date.now(),
): IssueWaitInfo {
  if (issue.status === "awaiting_human_merge") {
    const handoffElapsed = elapsedSinceIso(issue.handoff_at, nowMs);
    if (handoffElapsed !== null) {
      return {
        waitMs: handoffElapsed,
        label: "Since handoff",
        anchorIso: issue.handoff_at ?? null,
      };
    }
    if (issue.human_wait_ms > 0) {
      return {
        waitMs: issue.human_wait_ms,
        label: "Human wait",
        anchorIso: issue.updated_at,
      };
    }
    return {
      waitMs: elapsedSinceIso(issue.updated_at, nowMs),
      label: "Since update",
      anchorIso: issue.updated_at,
    };
  }

  if (issue.status === "escalated") {
    const handoffElapsed = elapsedSinceIso(issue.handoff_at, nowMs);
    if (handoffElapsed !== null) {
      return {
        waitMs: handoffElapsed,
        label: "Escalated",
        anchorIso: issue.handoff_at ?? null,
      };
    }
    const updatedElapsed = elapsedSinceIso(issue.updated_at, nowMs);
    if (updatedElapsed !== null) {
      return {
        waitMs: updatedElapsed,
        label: "Escalated",
        anchorIso: issue.updated_at,
      };
    }
    return {
      waitMs: issue.human_wait_ms > 0 ? issue.human_wait_ms : null,
      label: "Human wait",
      anchorIso: null,
    };
  }

  if (issue.status === "awaiting_review") {
    const prElapsed = elapsedSinceIso(issue.pr_opened_at, nowMs);
    if (prElapsed !== null) {
      return {
        waitMs: prElapsed,
        label: "Since PR opened",
        anchorIso: issue.pr_opened_at ?? null,
      };
    }
    if (issue.peer_review_queue_wait_ms > 0) {
      return {
        waitMs: issue.peer_review_queue_wait_ms,
        label: "Review wait",
        anchorIso: issue.updated_at,
      };
    }
    return {
      waitMs: elapsedSinceIso(issue.updated_at, nowMs),
      label: "Since update",
      anchorIso: issue.updated_at,
    };
  }

  const claimedElapsed = elapsedSinceIso(issue.first_claimed_at, nowMs);
  if (claimedElapsed !== null) {
    return {
      waitMs: claimedElapsed,
      label: "Since claimed",
      anchorIso: issue.first_claimed_at ?? null,
    };
  }
  return {
    waitMs: elapsedSinceIso(issue.updated_at, nowMs),
    label: "Since update",
    anchorIso: issue.updated_at,
  };
}

export function formatWaitDuration(waitMs: number | null): string {
  if (waitMs === null || !Number.isFinite(waitMs) || waitMs < 0) {
    return "—";
  }
  return formatElapsedDuration(waitMs);
}
