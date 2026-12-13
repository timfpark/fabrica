import type { components } from "../../api/client";
import type { SparklineInputSample } from "../../charts/sparklineGeometry";
import { formatDurationMs } from "../../lib/format";

export type ActiveWorkSummary = components["schemas"]["ActiveWorkSummary"];
export type KpisSummaryResponse = components["schemas"]["KpisSummaryResponse"];
export type LocksHealthResponse = components["schemas"]["LocksHealthResponse"];
export type DurationDistribution =
  components["schemas"]["DurationDistribution"];
export type PhaseBreakdownSummary =
  components["schemas"]["PhaseBreakdownSummary"];
export type ReviewsEffectivenessResponse =
  components["schemas"]["ReviewsEffectivenessResponse"];
export type ReviewEffectivenessGroup =
  components["schemas"]["ReviewEffectivenessGroup"];
export type CommandBaselinesResponse =
  components["schemas"]["CommandBaselinesResponse"];
export type CommandBaselineGroup =
  components["schemas"]["CommandBaselineGroup"];
export type CommandBaselineSample =
  components["schemas"]["CommandBaselineSample"];
export type CiBaselinesResponse = components["schemas"]["CiBaselinesResponse"];
export type CiBaselineGroup = components["schemas"]["CiBaselineGroup"];
export type CiBaselineSample = components["schemas"]["CiBaselineSample"];

export interface EscalationEntry {
  readonly reason: string;
  readonly count: number;
}

export interface ReviewDispositionMetrics {
  readonly totalFindings: number;
  readonly dispositionTotal: number;
  readonly fixedRate: number | null;
  readonly disputedRate: number | null;
  readonly deferredRate: number | null;
}

export interface PairedCommandBaselineRow {
  readonly key: string;
  readonly repo: string;
  readonly command_fingerprint: string;
  readonly cache_state: string;
  readonly host_profile_hash: string;
  readonly preMerge: CommandBaselineGroup | null;
  readonly postMerge: CommandBaselineGroup | null;
}

export interface PairedCiBaselineRow {
  readonly key: string;
  readonly repo: string;
  readonly check_name: string;
  readonly runner_label: string;
  readonly preMerge: CiBaselineGroup | null;
  readonly postMerge: CiBaselineGroup | null;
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

  return {
    totalFindings,
    dispositionTotal,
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

export function pairCommandBaselines(
  groups: ReadonlyArray<CommandBaselineGroup>,
): ReadonlyArray<PairedCommandBaselineRow> {
  const map = new Map<
    string,
    {
      repo: string;
      command_fingerprint: string;
      cache_state: string;
      host_profile_hash: string;
      preMerge: CommandBaselineGroup | null;
      postMerge: CommandBaselineGroup | null;
    }
  >();

  for (const group of groups) {
    const key = [
      group.repo,
      group.command_fingerprint,
      group.cache_state,
      group.host_profile_hash,
    ].join("\0");
    let entry = map.get(key);
    if (entry === undefined) {
      entry = {
        repo: group.repo,
        command_fingerprint: group.command_fingerprint,
        cache_state: group.cache_state,
        host_profile_hash: group.host_profile_hash,
        preMerge: null,
        postMerge: null,
      };
      map.set(key, entry);
    }

    if (group.branch_context === "pr") {
      entry.preMerge = group;
    } else if (group.branch_context === "main") {
      entry.postMerge = group;
    } else if (entry.preMerge === null) {
      entry.preMerge = group;
    }
  }

  return Array.from(map.entries())
    .map(([key, entry]) => ({ key, ...entry }))
    .sort((a, b) => {
      const repoCmp = a.repo.localeCompare(b.repo);
      if (repoCmp !== 0) {
        return repoCmp;
      }
      const cmdCmp = a.command_fingerprint.localeCompare(b.command_fingerprint);
      if (cmdCmp !== 0) {
        return cmdCmp;
      }
      const cacheCmp = a.cache_state.localeCompare(b.cache_state);
      if (cacheCmp !== 0) {
        return cacheCmp;
      }
      return a.host_profile_hash.localeCompare(b.host_profile_hash);
    });
}

export function pairCiBaselines(
  groups: ReadonlyArray<CiBaselineGroup>,
): ReadonlyArray<PairedCiBaselineRow> {
  const map = new Map<
    string,
    {
      repo: string;
      check_name: string;
      runner_label: string;
      preMerge: CiBaselineGroup | null;
      postMerge: CiBaselineGroup | null;
    }
  >();

  for (const group of groups) {
    const key = [group.repo, group.check_name, group.runner_label].join("\0");
    let entry = map.get(key);
    if (entry === undefined) {
      entry = {
        repo: group.repo,
        check_name: group.check_name,
        runner_label: group.runner_label,
        preMerge: null,
        postMerge: null,
      };
      map.set(key, entry);
    }

    if (group.branch_context === "pr") {
      entry.preMerge = group;
    } else if (group.branch_context === "main") {
      entry.postMerge = group;
    } else if (entry.preMerge === null) {
      entry.preMerge = group;
    }
  }

  return Array.from(map.entries())
    .map(([key, entry]) => ({ key, ...entry }))
    .sort((a, b) => {
      const repoCmp = a.repo.localeCompare(b.repo);
      if (repoCmp !== 0) {
        return repoCmp;
      }
      const checkCmp = a.check_name.localeCompare(b.check_name);
      if (checkCmp !== 0) {
        return checkCmp;
      }
      return a.runner_label.localeCompare(b.runner_label);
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

export function toCommandSparklineSamples(
  samples: ReadonlyArray<CommandBaselineSample>,
): ReadonlyArray<SparklineInputSample> {
  return samples.map((sample) => {
    const hasExit = sample.exit_code !== null && sample.exit_code !== undefined;
    const status = !hasExit
      ? "neutral"
      : sample.exit_code === 0
        ? "ok"
        : "fail";
    const detail = hasExit ? `exit ${sample.exit_code}` : undefined;
    return detail !== undefined
      ? { ts: sample.ts, duration_ms: sample.duration_ms, status, detail }
      : { ts: sample.ts, duration_ms: sample.duration_ms, status };
  });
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
