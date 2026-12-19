import type { components } from "../../api/client";
import type { SparklineInputSample } from "../../charts/sparklineGeometry";
import type { TimeBounds } from "../../lib/filters";
import { formatDurationMs } from "../../lib/format";
import type { SnapshotResult } from "../../lib/useScopedSnapshot";

export type ActiveWorkSummary = components["schemas"]["ActiveWorkSummary"];
export type ConwipCapacitySummary =
  components["schemas"]["ConwipCapacitySummary"];
export type RepoConwipCapacity = components["schemas"]["RepoConwipCapacity"];
export type KpisSummaryResponse = components["schemas"]["KpisSummaryResponse"];

export const CONWIP_SSE_DEBOUNCE_MS = 2_000;
export const CONWIP_SSE_MAX_WAIT_MS = 5_000;
export type DurationDistribution =
  components["schemas"]["DurationDistribution"];
export type PhaseBreakdownSummary =
  components["schemas"]["PhaseBreakdownSummary"];
export type ReviewsEffectivenessResponse =
  components["schemas"]["ReviewsEffectivenessResponse"];
export type ReviewEffectivenessGroup =
  components["schemas"]["ReviewEffectivenessGroup"];
export type CiBaselinesResponse = components["schemas"]["CiBaselinesResponse"];
export type CiBaselineGroup = components["schemas"]["CiBaselineGroup"];
export type CiBaselineSample = components["schemas"]["CiBaselineSample"];
export type ThroughputSeriesResponse =
  components["schemas"]["ThroughputSeriesResponse"];

export interface KpisScopeFilters {
  readonly repo: string | null;
  readonly agent: string | null;
  readonly window: string;
  readonly from: string | null;
  readonly to: string | null;
}

export function buildKpisScopeKey(filters: KpisScopeFilters): string {
  return JSON.stringify([
    filters.repo,
    filters.agent,
    filters.window,
    filters.from,
    filters.to,
  ]);
}

export function buildKpisQuery(
  { repo, agent }: KpisScopeFilters,
  bounds: TimeBounds,
) {
  return {
    ...bounds,
    ...(repo !== null && { repo }),
    ...(agent !== null && { agent }),
  };
}

export function kpiSnapshot<T>(
  { data, response }: { data?: T; response: Response },
  label?: string,
): SnapshotResult<T> {
  if (data !== undefined) {
    return { data, notFound: false, errorMessage: null };
  }
  const status = `HTTP ${response.status}`;
  return {
    data: null,
    notFound: response.status === 404,
    errorMessage: label ? `Unable to load ${label} (${status})` : status,
  };
}

export interface EscalationEntry {
  readonly reason: string;
  readonly count: number;
}

export interface ReviewDispositionMetrics {
  readonly totalFindings: number;
  readonly dispositionTotal: number;
  readonly noFindingsToDisposition: boolean;
  readonly fixedRate: number | null;
  readonly disputedRate: number | null;
  readonly deferredRate: number | null;
}

export interface PairedCiBaselineRow {
  readonly key: string;
  readonly repo: string;
  readonly check_name: string;
  readonly runner_label: string;
  readonly preMerge: CiBaselineGroup | null;
  readonly postMerge: CiBaselineGroup | null;
  readonly otherContext: CiBaselineGroup | null;
}

export interface P50DeltaDisplay {
  readonly label: string;
  readonly direction: "faster" | "slower" | "neutral";
}

const INTEGER_FORMATTER = new Intl.NumberFormat("en-US", {
  maximumFractionDigits: 0,
});

export function formatInteger(value: number): string {
  if (!Number.isFinite(value)) {
    return "0";
  }
  return INTEGER_FORMATTER.format(value);
}

export function formatCredits(value: number | null | undefined): string {
  if (value === null || value === undefined || !Number.isFinite(value)) {
    return "—";
  }
  return value.toFixed(2);
}

export function formatTokensPerMerge(value: number | null | undefined): string {
  if (value === null || value === undefined || !Number.isFinite(value)) {
    return "—";
  }
  if (value <= 0) {
    return "0";
  }
  if (value >= 1_000_000) {
    return `${(value / 1_000_000).toFixed(1)}M`;
  }
  if (value >= 1_000) {
    return `${(value / 1_000).toFixed(1)}k`;
  }
  return INTEGER_FORMATTER.format(Math.round(value));
}

export function sortEscalations(
  escalationsByReason: Readonly<Record<string, number>>,
): ReadonlyArray<EscalationEntry> {
  return Object.entries(escalationsByReason)
    .filter(([, count]) => Number.isFinite(count) && count > 0)
    .map(([reason, count]) => ({ reason, count }))
    .sort((a, b) => {
      if (b.count !== a.count) {
        return b.count - a.count;
      }
      return a.reason.localeCompare(b.reason);
    });
}

export function sumEscalations(
  escalationsByReason: Readonly<Record<string, number>>,
): number {
  let total = 0;
  for (const count of Object.values(escalationsByReason)) {
    if (Number.isFinite(count) && count > 0) {
      total += count;
    }
  }
  return total;
}

export function computeAutonomousMergedPrs(
  summary: KpisSummaryResponse,
): number {
  return Math.max(0, summary.merged_prs - summary.human_merged_prs);
}

export function formatReworkRounds(value: number | null | undefined): string {
  if (value === null || value === undefined || !Number.isFinite(value)) {
    return "—";
  }
  return value.toFixed(2);
}

export function computeReviewDispositions(
  group: ReviewEffectivenessGroup,
): ReviewDispositionMetrics {
  const blocking = Math.max(0, group.blocking_findings);
  const nonBlocking = Math.max(0, group.non_blocking_findings);
  const totalFindings = blocking + nonBlocking;

  const fixed = Math.max(0, group.fixed_count);
  const disputed = Math.max(0, group.disputed_count);
  const deferred = Math.max(0, group.deferred_count);
  const dispositionTotal = fixed + disputed + deferred;
  const noFindingsToDisposition =
    group.review_count > 0 && totalFindings === 0 && dispositionTotal === 0;

  return {
    totalFindings,
    dispositionTotal,
    noFindingsToDisposition,
    fixedRate: dispositionTotal > 0 ? fixed / dispositionTotal : null,
    disputedRate: dispositionTotal > 0 ? disputed / dispositionTotal : null,
    deferredRate: dispositionTotal > 0 ? deferred / dispositionTotal : null,
  };
}

export function sortReviewEffectivenessGroups(
  groups: ReadonlyArray<ReviewEffectivenessGroup>,
): ReadonlyArray<ReviewEffectivenessGroup> {
  return groups.slice().sort((a, b) => {
    if (b.review_count !== a.review_count) {
      return b.review_count - a.review_count;
    }
    const authorCmp = a.author_model.localeCompare(b.author_model);
    if (authorCmp !== 0) {
      return authorCmp;
    }
    return a.reviewer_model.localeCompare(b.reviewer_model);
  });
}

export function hasPostMergeCiBaselines(
  groups: ReadonlyArray<CiBaselineGroup>,
): boolean {
  return groups.some((group) => group.branch_context === "main");
}

export function formatBranchContextBadge(branchContext: string): string {
  const trimmed = branchContext.trim();
  return trimmed.length > 0 ? trimmed : "unknown";
}

export function pairCiBaselines(
  groups: ReadonlyArray<CiBaselineGroup>,
): ReadonlyArray<PairedCiBaselineRow> {
  const standardMap = new Map<
    string,
    {
      repo: string;
      check_name: string;
      runner_label: string;
      preMerge: CiBaselineGroup | null;
      postMerge: CiBaselineGroup | null;
    }
  >();
  const otherRows = new Map<string, PairedCiBaselineRow>();

  for (const group of groups) {
    if (group.branch_context === "pr" || group.branch_context === "main") {
      const key = [
        "standard",
        group.repo,
        group.check_name,
        group.runner_label,
      ].join("\0");
      let entry = standardMap.get(key);
      if (entry === undefined) {
        entry = {
          repo: group.repo,
          check_name: group.check_name,
          runner_label: group.runner_label,
          preMerge: null,
          postMerge: null,
        };
        standardMap.set(key, entry);
      }

      if (group.branch_context === "pr") {
        entry.preMerge = group;
      } else {
        entry.postMerge = group;
      }
    } else {
      const normalizedContext = formatBranchContextBadge(group.branch_context);
      const key = [
        "other",
        group.repo,
        group.check_name,
        group.runner_label,
        normalizedContext,
      ].join("\0");
      otherRows.set(key, {
        key,
        repo: group.repo,
        check_name: group.check_name,
        runner_label: group.runner_label,
        preMerge: null,
        postMerge: null,
        otherContext: group,
      });
    }
  }

  const rows: PairedCiBaselineRow[] = [
    ...Array.from(standardMap.entries()).map(([key, entry]) => ({
      key,
      ...entry,
      otherContext: null,
    })),
    ...otherRows.values(),
  ];

  return rows.sort((a, b) => {
    const repoCmp = a.repo.localeCompare(b.repo);
    if (repoCmp !== 0) {
      return repoCmp;
    }
    const checkCmp = a.check_name.localeCompare(b.check_name);
    if (checkCmp !== 0) {
      return checkCmp;
    }
    const runnerCmp = a.runner_label.localeCompare(b.runner_label);
    if (runnerCmp !== 0) {
      return runnerCmp;
    }
    const aIsOther = a.otherContext !== null ? 1 : 0;
    const bIsOther = b.otherContext !== null ? 1 : 0;
    if (aIsOther !== bIsOther) {
      return aIsOther - bIsOther;
    }
    return (a.otherContext?.branch_context ?? "").localeCompare(
      b.otherContext?.branch_context ?? "",
    );
  });
}

export function formatP50Delta(
  preP50Ms: number | null | undefined,
  postP50Ms: number | null | undefined,
): P50DeltaDisplay {
  if (
    preP50Ms === null ||
    preP50Ms === undefined ||
    postP50Ms === null ||
    postP50Ms === undefined ||
    !Number.isFinite(preP50Ms) ||
    !Number.isFinite(postP50Ms)
  ) {
    return { label: "—", direction: "neutral" };
  }

  const diff = postP50Ms - preP50Ms;
  if (Math.abs(diff) < 1) {
    return { label: "0ms", direction: "neutral" };
  }

  if (diff > 0) {
    return { label: `+${formatDurationMs(diff)}`, direction: "slower" };
  }
  return { label: `-${formatDurationMs(Math.abs(diff))}`, direction: "faster" };
}

export function toCiSparklineSamples(
  samples: ReadonlyArray<CiBaselineSample>,
): ReadonlyArray<SparklineInputSample> {
  return samples.map((sample) => {
    const conclusion = sample.conclusion ?? null;
    const status =
      conclusion === null
        ? "neutral"
        : conclusion === "success" || conclusion === "neutral"
          ? "ok"
          : "fail";
    return conclusion !== null
      ? {
          ts: sample.ts,
          duration_ms: sample.duration_ms,
          status,
          detail: conclusion,
        }
      : { ts: sample.ts, duration_ms: sample.duration_ms, status };
  });
}
