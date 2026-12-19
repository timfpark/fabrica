import type { components } from "../../api/client";
import type { PhaseGanttSelection } from "../../charts/phaseGanttGeometry";
import { formatCompactUtc } from "../../lib/format";

export type AgentRoleFilter = components["schemas"]["AgentRoleFilter"];
export type IssueLifecycleStatus =
  components["schemas"]["IssueLifecycleStatus"];
export type IssueLifecycleSummary =
  components["schemas"]["IssueLifecycleSummary"];
export type IssuesListResponse = components["schemas"]["IssuesListResponse"];
export type IssueTimelineResponse =
  components["schemas"]["IssueTimelineResponse"];
export type PhaseSpan = components["schemas"]["PhaseSpan"];
export type StageBreakdownItem = components["schemas"]["StageBreakdownItem"];
export type TimelineEntry = components["schemas"]["TimelineEntry"];
export type TimelineEntrySource = components["schemas"]["TimelineEntrySource"];

export const DEFAULT_ISSUES_LIMIT = 50;
export const MAX_DETAIL_VALUE_LENGTH = 160;
export const DEFAULT_ISSUE_STATUS_FILTER: IssueLifecycleStatus = "merged";
export const ALL_ISSUE_STATUSES_PARAM = "all";
export const IN_FLIGHT_ISSUE_STATUSES: ReadonlyArray<IssueLifecycleStatus> = [
  "in_progress",
  "awaiting_review",
];
export const IN_FLIGHT_ISSUE_STATUS_PARAM = "in_progress,awaiting_review";

export const ISSUE_STATUS_OPTIONS: ReadonlyArray<{
  readonly value: IssueLifecycleStatus;
  readonly label: string;
}> = [
  { value: "open", label: "Open" },
  { value: "in_progress", label: "In Progress" },
  { value: "awaiting_review", label: "Awaiting Review" },
  { value: "awaiting_human_merge", label: "Awaiting Human Merge" },
  { value: "merged", label: "Merged" },
  { value: "closed", label: "Closed" },
  { value: "escalated", label: "Escalated" },
];

export const AGENT_ROLE_OPTIONS: ReadonlyArray<{
  readonly value: AgentRoleFilter;
  readonly label: string;
}> = [
  { value: "any", label: "Any role" },
  { value: "author", label: "Author" },
  { value: "reviewer", label: "Reviewer" },
];

const ISSUE_STATUS_SET = new Set<string>(
  ISSUE_STATUS_OPTIONS.map((option) => option.value),
);

const ISSUE_STATUS_ORDER = new Map<IssueLifecycleStatus, number>(
  ISSUE_STATUS_OPTIONS.map((option, index) => [option.value, index]),
);

const AGENT_ROLE_SET = new Set<string>(
  AGENT_ROLE_OPTIONS.map((option) => option.value),
);

const ISSUE_STATUS_LABELS: Readonly<Record<IssueLifecycleStatus, string>> = {
  open: "Open",
  in_progress: "In Progress",
  awaiting_review: "Awaiting Review",
  awaiting_human_merge: "Awaiting Human Merge",
  merged: "Merged",
  closed: "Closed",
  escalated: "Escalated",
};

export function isIssueLifecycleStatus(
  value: string | null,
): value is IssueLifecycleStatus {
  return value !== null && ISSUE_STATUS_SET.has(value);
}

export function parseIssueStatusList(
  raw: string | null,
): ReadonlyArray<IssueLifecycleStatus> | null {
  if (raw === null) {
    return null;
  }
  const statuses: IssueLifecycleStatus[] = [];
  for (const segment of raw.split(",")) {
    const token = segment.trim();
    if (token.length === 0 || !isIssueLifecycleStatus(token)) {
      return null;
    }
    if (!statuses.includes(token)) {
      statuses.push(token);
    }
  }
  if (statuses.length === 0) {
    return null;
  }
  statuses.sort(
    (a, b) =>
      (ISSUE_STATUS_ORDER.get(a) ?? 0) - (ISSUE_STATUS_ORDER.get(b) ?? 0),
  );
  return statuses;
}

export function serializeIssueStatusList(
  statuses: ReadonlyArray<IssueLifecycleStatus>,
): string {
  return statuses.join(",");
}

export function resolveIssueStatusFilter(
  rawStatus: string | null,
): string | null {
  if (rawStatus !== null && rawStatus.trim() === ALL_ISSUE_STATUSES_PARAM) {
    return null;
  }
  const parsed = parseIssueStatusList(rawStatus);
  if (parsed !== null) {
    return serializeIssueStatusList(parsed);
  }
  return DEFAULT_ISSUE_STATUS_FILTER;
}

export function isBuiltInIssueStatusFilter(value: string): boolean {
  return (
    value === IN_FLIGHT_ISSUE_STATUS_PARAM || isIssueLifecycleStatus(value)
  );
}

export function formatIssueStatusFilterLabel(value: string): string {
  if (value === IN_FLIGHT_ISSUE_STATUS_PARAM) {
    return "In Flight";
  }
  const parsed = parseIssueStatusList(value);
  if (parsed === null) {
    return value;
  }
  return parsed.map(formatIssueLifecycleStatus).join(", ");
}

export interface EffectiveIssueRecency {
  readonly timestamp: string;
  readonly label: "Merged" | "Closed" | "Updated";
  readonly tooltip: string;
}

export type IssueRecencyColumnHeader = "Merged" | "Closed" | "Last Activity";

export function getIssueRecencyColumnHeader(
  statusFilter: string | null,
): IssueRecencyColumnHeader {
  if (statusFilter === "merged") {
    return "Merged";
  }
  if (statusFilter === "closed") {
    return "Closed";
  }
  return "Last Activity";
}

export function formatIssuesEmptyDescription(params: {
  readonly statusFilter: string | null;
  readonly roleFilter: AgentRoleFilter;
  readonly repo: string | null;
  readonly agent: string | null;
}): string {
  const hasOtherFilters =
    params.roleFilter !== "any" ||
    params.repo !== null ||
    params.agent !== null;

  if (params.statusFilter !== null) {
    const statusLabel = formatIssueStatusFilterLabel(params.statusFilter);
    if (hasOtherFilters) {
      return `No ${statusLabel} issues were found in the selected scope and time window (Status filter: ${statusLabel}). Switch Status to All statuses or broaden the role, repository, agent, or time window filters.`;
    }
    return `No ${statusLabel} issues were found in the selected time window (Status filter: ${statusLabel}). Switch Status to All statuses to view all tracked issues, or widen the time window.`;
  }

  if (hasOtherFilters) {
    return "Try broadening the role, repository, agent, or time window filters.";
  }

  return "No tracked issue lifecycles have been recorded in the selected time window.";
}

export function getEffectiveIssueRecency(
  issue: Pick<IssueLifecycleSummary, "merged_at" | "closed_at" | "updated_at">,
): EffectiveIssueRecency {
  if (
    issue.merged_at !== undefined &&
    issue.merged_at !== null &&
    issue.merged_at.length > 0
  ) {
    return {
      timestamp: issue.merged_at,
      label: "Merged",
      tooltip: `Merged ${formatCompactUtc(issue.merged_at)}`,
    };
  }
  if (
    issue.closed_at !== undefined &&
    issue.closed_at !== null &&
    issue.closed_at.length > 0
  ) {
    return {
      timestamp: issue.closed_at,
      label: "Closed",
      tooltip: `Closed ${formatCompactUtc(issue.closed_at)}`,
    };
  }
  return {
    timestamp: issue.updated_at,
    label: "Updated",
    tooltip: `Updated ${formatCompactUtc(issue.updated_at)}`,
  };
}

export function isAgentRoleFilter(
  value: string | null,
): value is AgentRoleFilter {
  return value !== null && AGENT_ROLE_SET.has(value);
}

export function isActiveIssueStatus(status: IssueLifecycleStatus): boolean {
  return status !== "merged" && status !== "closed";
}

export function formatIssueLifecycleStatus(
  status: IssueLifecycleStatus,
): string {
  return ISSUE_STATUS_LABELS[status];
}

export function formatTimelineSourceLabel(source: TimelineEntrySource): string {
  return source === "git_hub" ? "GitHub" : "Runner";
}

export function parsePositiveIssueNumber(
  raw: string | undefined,
): number | null {
  if (raw === undefined || !/^\d+$/.test(raw)) {
    return null;
  }
  const parsed = Number(raw);
  return Number.isSafeInteger(parsed) && parsed > 0 ? parsed : null;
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

export function appendPaginatedIssues(
  previous: ReadonlyArray<IssueLifecycleSummary>,
  nextPage: ReadonlyArray<IssueLifecycleSummary>,
): ReadonlyArray<IssueLifecycleSummary> {
  if (nextPage.length === 0) {
    return previous;
  }
  const seen = new Set(previous.map(getIssueKey));
  const merged = previous.slice();
  for (const incoming of nextPage) {
    const key = getIssueKey(incoming);
    if (!seen.has(key)) {
      seen.add(key);
      merged.push(incoming);
    }
  }
  return merged;
}

export function updateVisibleIssueSummary(
  previous: ReadonlyArray<IssueLifecycleSummary>,
  incoming: IssueLifecycleSummary,
): ReadonlyArray<IssueLifecycleSummary> {
  const idx = previous.findIndex(
    (item) =>
      item.repo === incoming.repo &&
      item.issue_number === incoming.issue_number,
  );
  if (idx === -1) {
    return previous;
  }
  const next = previous.slice();
  next[idx] = incoming;
  return next;
}

export function sortTimelineEntriesChronologically(
  entries: ReadonlyArray<TimelineEntry>,
): ReadonlyArray<TimelineEntry> {
  return entries
    .map((entry, index) => ({
      entry,
      index,
      tsMs: Date.parse(entry.ts),
    }))
    .sort((a, b) => {
      const aValid = !Number.isNaN(a.tsMs);
      const bValid = !Number.isNaN(b.tsMs);
      if (aValid && bValid && a.tsMs !== b.tsMs) {
        return a.tsMs - b.tsMs;
      }
      if (aValid !== bValid) {
        return aValid ? -1 : 1;
      }
      return a.index - b.index;
    })
    .map((item) => item.entry);
}

export function shouldLinkTimelineActor(entry: TimelineEntry): boolean {
  const actor = entry.agent_or_actor?.trim() ?? "";
  if (actor.length === 0) {
    return false;
  }
  return entry.source === "runner" || actor.endsWith("[bot]");
}

export function highlightedTraceEntries(
  entries: readonly TimelineEntry[],
  selection: PhaseGanttSelection,
): ReadonlySet<TimelineEntry> {
  const start = Date.parse(selection.startAt);
  const end = Date.parse(selection.endAt);
  const stages =
    selection.kind === "cycle"
      ? selection.stages
      : selection.stage === null
        ? []
        : [selection.stage];
  return new Set(
    entries.filter((entry) => {
      const ts = Date.parse(entry.ts);
      // Opening and completion events can land exactly on either boundary.
      return (
        ts >= start &&
        ts <= end &&
        (stages.length === 0 || stages.includes(entry.stage ?? ""))
      );
    }),
  );
}

const RECLAIM_TRIGGERS = new Map([
  ["review_submitted", "Review submitted"],
  ["ci_completed", "CI completed"],
  ["human_unblocked", "Human unblocked"],
]);

export function prReclaimWaits(entries: readonly TimelineEntry[]) {
  const waits = new Map<string, number[]>();
  for (const { source, event, details } of entries) {
    if (
      source !== "runner" ||
      event !== "work.claimed" ||
      typeof details !== "object" ||
      details === null ||
      !("tier" in details) ||
      details.tier !== 1 ||
      !("target_type" in details) ||
      details.target_type !== "pr" ||
      !("wait_trigger" in details) ||
      !("queue_wait_ms" in details)
    ) {
      continue;
    }
    const { wait_trigger, queue_wait_ms: ms } = details;
    const trigger =
      typeof wait_trigger === "string"
        ? RECLAIM_TRIGGERS.get(wait_trigger)
        : undefined;
    if (
      trigger === undefined ||
      typeof ms !== "number" ||
      !Number.isSafeInteger(ms) ||
      ms < 0
    ) {
      continue;
    }
    const samples = waits.get(trigger) ?? [];
    samples.push(ms);
    waits.set(trigger, samples);
  }
  return waits;
}

function truncateText(value: string, maxLength: number): string {
  const normalized = value.replace(/\s+/g, " ").trim();
  if (normalized.length <= maxLength) {
    return normalized;
  }
  return `${normalized.slice(0, Math.max(0, maxLength - 1))}…`;
}

function stringifyDetailValue(value: unknown): string {
  if (value === null) {
    return "null";
  }
  if (typeof value === "string") {
    return truncateText(value, MAX_DETAIL_VALUE_LENGTH);
  }
  if (typeof value === "number" || typeof value === "boolean") {
    return String(value);
  }
  try {
    return truncateText(JSON.stringify(value), MAX_DETAIL_VALUE_LENGTH);
  } catch {
    return "[unserializable]";
  }
}

export interface FormattedDetailPair {
  readonly key: string;
  readonly value: string;
}

export function formatTimelineDetails(
  details: unknown,
): ReadonlyArray<FormattedDetailPair> {
  if (details === null || details === undefined) {
    return [];
  }
  if (typeof details === "object" && !Array.isArray(details)) {
    const pairs: FormattedDetailPair[] = [];
    for (const [key, rawValue] of Object.entries(details)) {
      if (rawValue === undefined || rawValue === null) {
        continue;
      }
      if (typeof rawValue === "string" && rawValue.trim().length === 0) {
        continue;
      }
      pairs.push({ key, value: stringifyDetailValue(rawValue) });
    }
    return pairs;
  }
  const rendered = stringifyDetailValue(details);
  if (rendered.length === 0) {
    return [];
  }
  return [{ key: "details", value: rendered }];
}

export function isAlertTimelineEvent(eventName: string): boolean {
  const lower = eventName.toLowerCase();
  return (
    lower.includes("escalat") ||
    lower.includes("fail") ||
    lower.includes("error") ||
    lower.includes("timeout")
  );
}
