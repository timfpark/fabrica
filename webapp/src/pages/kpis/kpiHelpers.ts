import type { components } from "../../api/client";

export type KpisSummaryResponse = components["schemas"]["KpisSummaryResponse"];
export type LocksHealthResponse = components["schemas"]["LocksHealthResponse"];
export type DurationDistribution =
  components["schemas"]["DurationDistribution"];
export type PhaseBreakdownSummary =
  components["schemas"]["PhaseBreakdownSummary"];

export interface EscalationEntry {
  readonly reason: string;
  readonly count: number;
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
