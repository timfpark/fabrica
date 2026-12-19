import type { components } from "../api/client";
import { buildIssuesStatusPath } from "../lib/routes";

export type ConwipCapacitySummary =
  components["schemas"]["ConwipCapacitySummary"];
export type RepoConwipCapacity = components["schemas"]["RepoConwipCapacity"];

export type ConwipSegmentKind = "in_flight" | "awaiting_human_merge" | "free";

export interface ConwipGaugeInput {
  readonly activeConwip: number;
  readonly inFlightCount: number;
  readonly awaitingHumanMergeCount: number;
  readonly escalatedCount: number;
  readonly maxActiveBacklogItems: number | null;
  readonly overCapacity: boolean;
  readonly capConflict: boolean;
}

export interface ConwipBarSegment {
  readonly kind: ConwipSegmentKind;
  readonly label: string;
  readonly count: number;
  readonly share: number;
  readonly x: number;
  readonly width: number;
}

export interface ConwipBarLayoutOptions {
  readonly viewBoxWidth?: number;
  readonly viewBoxHeight?: number;
  readonly barHeight?: number;
  readonly minSegmentWidth?: number;
}

export interface ConwipBarLayout {
  readonly viewBoxWidth: number;
  readonly viewBoxHeight: number;
  readonly barY: number;
  readonly barHeight: number;
  readonly activeConwip: number;
  readonly inFlightCount: number;
  readonly awaitingHumanMergeCount: number;
  readonly escalatedCount: number;
  readonly cap: number | null;
  readonly freeCapacity: number | null;
  readonly overCapacity: boolean;
  readonly overCapDelta: number;
  readonly capConflict: boolean;
  readonly utilizationRatio: number | null;
  readonly utilizationPercentLabel: string | null;
  readonly summaryReadout: string;
  readonly segments: ReadonlyArray<ConwipBarSegment>;
}

export interface ConwipStatusLinks {
  readonly inFlightHref: string;
  readonly humanMergeHref: string;
  readonly escalatedHref: string;
}

export interface ConwipGaugeRowSpec {
  readonly id: string;
  readonly kind: "aggregate" | "repo";
  readonly label: string;
  readonly repo: string | null;
  readonly linkRepo: string | null;
  readonly input: ConwipGaugeInput;
  readonly partialCapNote: string | null;
}

export interface ConwipDisplayPlan {
  readonly aggregate: ConwipGaugeRowSpec | null;
  readonly repos: ReadonlyArray<ConwipGaugeRowSpec>;
  readonly isEmpty: boolean;
}

export const DEFAULT_CONWIP_BAR_VIEWBOX_WIDTH = 400;
export const DEFAULT_CONWIP_BAR_VIEWBOX_HEIGHT = 20;
export const DEFAULT_CONWIP_BAR_HEIGHT = 14;
export const DEFAULT_CONWIP_MIN_SEGMENT_WIDTH = 6;

const INTEGER_FORMATTER = new Intl.NumberFormat("en-US", {
  maximumFractionDigits: 0,
});

function formatCount(value: number): string {
  if (!Number.isFinite(value)) {
    return "0";
  }
  return INTEGER_FORMATTER.format(value);
}

function sanitizeCount(value: number | null | undefined): number {
  if (
    value === null ||
    value === undefined ||
    !Number.isFinite(value) ||
    value <= 0
  ) {
    return 0;
  }
  return Math.trunc(value);
}

function sanitizePositiveCap(value: number | null | undefined): number | null {
  if (
    value === null ||
    value === undefined ||
    !Number.isFinite(value) ||
    value <= 0
  ) {
    return null;
  }
  return Math.trunc(value);
}

interface RawSegment {
  readonly kind: ConwipSegmentKind;
  readonly label: string;
  readonly count: number;
  readonly share: number;
}

function layoutHorizontalSegments(
  rawSegments: ReadonlyArray<RawSegment>,
  viewBoxWidth: number,
  minSegmentWidth: number,
): ReadonlyArray<ConwipBarSegment> {
  if (rawSegments.length === 0 || viewBoxWidth <= 0) {
    return [];
  }

  const effectiveMin = Math.min(
    minSegmentWidth,
    viewBoxWidth / rawSegments.length,
  );
  const widths = new Array<number>(rawSegments.length).fill(0);
  const clamped = new Array<boolean>(rawSegments.length).fill(false);

  // Iteratively enforce minimum visible width on tiny segments while scaling
  // remaining segments proportionally so total width matches viewBoxWidth.
  for (let iter = 0; iter <= rawSegments.length; iter += 1) {
    let clampedWidthSum = 0;
    let remainingShareSum = 0;
    for (let i = 0; i < rawSegments.length; i += 1) {
      if (clamped[i]) {
        clampedWidthSum += widths[i] ?? 0;
      } else {
        remainingShareSum += rawSegments[i]?.share ?? 0;
      }
    }

    const availableWidth = Math.max(0, viewBoxWidth - clampedWidthSum);
    let newlyClamped = false;

    for (let i = 0; i < rawSegments.length; i += 1) {
      if (clamped[i]) {
        continue;
      }
      const share = rawSegments[i]?.share ?? 0;
      const proportional =
        remainingShareSum > 0
          ? (share / remainingShareSum) * availableWidth
          : 0;
      if (proportional < effectiveMin) {
        widths[i] = effectiveMin;
        clamped[i] = true;
        newlyClamped = true;
      } else {
        widths[i] = proportional;
      }
    }

    if (!newlyClamped) {
      break;
    }
  }

  const segments: ConwipBarSegment[] = [];
  let cursor = 0;
  for (let i = 0; i < rawSegments.length; i += 1) {
    const raw = rawSegments[i]!;
    const isLast = i === rawSegments.length - 1;
    const width = isLast
      ? Math.max(0, viewBoxWidth - cursor)
      : Math.max(0, Math.min(widths[i] ?? 0, viewBoxWidth - cursor));
    segments.push({
      kind: raw.kind,
      label: raw.label,
      count: raw.count,
      share: raw.share,
      x: cursor,
      width,
    });
    cursor += width;
  }

  return segments;
}

export function computeConwipBarLayout(
  input: ConwipGaugeInput,
  options: ConwipBarLayoutOptions = {},
): ConwipBarLayout {
  const viewBoxWidth = options.viewBoxWidth ?? DEFAULT_CONWIP_BAR_VIEWBOX_WIDTH;
  const viewBoxHeight =
    options.viewBoxHeight ?? DEFAULT_CONWIP_BAR_VIEWBOX_HEIGHT;
  const barHeight = Math.min(
    options.barHeight ?? DEFAULT_CONWIP_BAR_HEIGHT,
    viewBoxHeight,
  );
  const barY = (viewBoxHeight - barHeight) / 2;
  const minSegmentWidth =
    options.minSegmentWidth ?? DEFAULT_CONWIP_MIN_SEGMENT_WIDTH;

  const inFlightCount = sanitizeCount(input.inFlightCount);
  const awaitingHumanMergeCount = sanitizeCount(input.awaitingHumanMergeCount);
  const escalatedCount = sanitizeCount(input.escalatedCount);
  const consumedSum = inFlightCount + awaitingHumanMergeCount;
  const activeConwip = Math.max(sanitizeCount(input.activeConwip), consumedSum);

  const cap = sanitizePositiveCap(input.maxActiveBacklogItems);
  const overCapacity =
    cap !== null && (input.overCapacity || activeConwip > cap);
  const overCapDelta =
    cap !== null && activeConwip > cap ? activeConwip - cap : 0;
  const freeCapacity = cap !== null ? Math.max(0, cap - activeConwip) : null;
  const utilizationRatio = cap !== null ? activeConwip / cap : null;

  let summaryReadout: string;
  let utilizationPercentLabel: string | null = null;
  if (cap === null) {
    summaryReadout = `${formatCount(activeConwip)} active`;
  } else if (overCapacity) {
    summaryReadout =
      overCapDelta > 0
        ? `${formatCount(activeConwip)} / ${formatCount(cap)} (+${formatCount(overCapDelta)} over cap)`
        : `${formatCount(activeConwip)} / ${formatCount(cap)} (over cap)`;
  } else {
    summaryReadout = `${formatCount(activeConwip)} / ${formatCount(cap)}`;
    utilizationPercentLabel = `${Math.round((activeConwip / cap) * 100)}%`;
  }

  const rawSegments: RawSegment[] = [];
  if (cap !== null && !overCapacity) {
    const denominator = Math.max(cap, consumedSum + (freeCapacity ?? 0));
    if (denominator > 0) {
      if (inFlightCount > 0) {
        rawSegments.push({
          kind: "in_flight",
          label: "In Flight",
          count: inFlightCount,
          share: inFlightCount / denominator,
        });
      }
      if (awaitingHumanMergeCount > 0) {
        rawSegments.push({
          kind: "awaiting_human_merge",
          label: "Held by Human Merge",
          count: awaitingHumanMergeCount,
          share: awaitingHumanMergeCount / denominator,
        });
      }
      if (freeCapacity !== null && freeCapacity > 0) {
        rawSegments.push({
          kind: "free",
          label: "Free capacity",
          count: freeCapacity,
          share: freeCapacity / denominator,
        });
      }
    }
  } else if (consumedSum > 0) {
    // Either cap is unreported or active_conwip exceeds cap: fill bar to 100%
    // proportionally across In Flight and Held by Human Merge.
    if (inFlightCount > 0) {
      rawSegments.push({
        kind: "in_flight",
        label: "In Flight",
        count: inFlightCount,
        share: inFlightCount / consumedSum,
      });
    }
    if (awaitingHumanMergeCount > 0) {
      rawSegments.push({
        kind: "awaiting_human_merge",
        label: "Held by Human Merge",
        count: awaitingHumanMergeCount,
        share: awaitingHumanMergeCount / consumedSum,
      });
    }
  }

  const segments = layoutHorizontalSegments(
    rawSegments,
    viewBoxWidth,
    minSegmentWidth,
  );

  return {
    viewBoxWidth,
    viewBoxHeight,
    barY,
    barHeight,
    activeConwip,
    inFlightCount,
    awaitingHumanMergeCount,
    escalatedCount,
    cap,
    freeCapacity,
    overCapacity,
    overCapDelta,
    capConflict: input.capConflict,
    utilizationRatio,
    utilizationPercentLabel,
    summaryReadout,
    segments,
  };
}

export function buildConwipLinks(linkRepo: string | null): ConwipStatusLinks {
  return {
    inFlightHref: buildIssuesStatusPath(
      "in_progress,awaiting_review",
      linkRepo,
    ),
    humanMergeHref: buildIssuesStatusPath("awaiting_human_merge", linkRepo),
    escalatedHref: buildIssuesStatusPath("escalated", linkRepo),
  };
}

export function formatConwipAriaLabel(
  label: string,
  layout: ConwipBarLayout,
): string {
  const parts: string[] = [];
  if (layout.cap === null) {
    parts.push(
      `${label} CONWIP utilization: ${layout.summaryReadout}, cap unreported`,
    );
  } else if (layout.overCapacity) {
    parts.push(`${label} CONWIP utilization: ${layout.summaryReadout}`);
  } else {
    const pct =
      layout.utilizationPercentLabel !== null
        ? ` (${layout.utilizationPercentLabel})`
        : "";
    parts.push(`${label} CONWIP utilization: ${layout.summaryReadout}${pct}`);
  }

  parts.push(`In Flight ${formatCount(layout.inFlightCount)}`);
  parts.push(
    `Held by Human Merge ${formatCount(layout.awaitingHumanMergeCount)}`,
  );
  if (layout.freeCapacity !== null) {
    parts.push(`Free capacity ${formatCount(layout.freeCapacity)}`);
  }
  parts.push(
    `Escalated ${formatCount(layout.escalatedCount)} (excluded from CONWIP slots)`,
  );
  return parts.join("; ");
}

function repoToGaugeInput(row: RepoConwipCapacity): ConwipGaugeInput {
  return {
    activeConwip: row.active_conwip,
    inFlightCount: row.in_flight_count,
    awaitingHumanMergeCount: row.awaiting_human_merge_count,
    escalatedCount: row.escalated_count,
    maxActiveBacklogItems: row.max_active_backlog_items ?? null,
    overCapacity: row.over_capacity,
    capConflict: row.cap_conflict,
  };
}

export function buildConwipDisplayPlan(
  capacity: ConwipCapacitySummary,
  activeRepo: string | null,
): ConwipDisplayPlan {
  const sortedRepos = capacity.repos
    .slice()
    .sort((a, b) => a.repo.localeCompare(b.repo));

  const repoSpecs: ConwipGaugeRowSpec[] = sortedRepos.map((row) => ({
    id: `repo:${row.repo}`,
    kind: "repo",
    label: row.repo,
    repo: row.repo,
    linkRepo: row.repo,
    input: repoToGaugeInput(row),
    partialCapNote: null,
  }));

  const hasAnyCapConflict = sortedRepos.some((row) => row.cap_conflict);
  const aggregateCap = sanitizePositiveCap(capacity.max_active_backlog_items);
  const reposWithCap = sanitizeCount(capacity.repos_with_cap);
  const reposTotal = Math.max(
    sanitizeCount(capacity.repos_total),
    sortedRepos.length,
  );
  const partialCapNote =
    aggregateCap === null && reposWithCap > 0 && reposWithCap < reposTotal
      ? `${formatCount(reposWithCap)} of ${formatCount(reposTotal)} repositories reported a CONWIP cap; aggregate denominator omitted until all repositories report.`
      : null;

  const aggregateInput: ConwipGaugeInput = {
    activeConwip: capacity.active_conwip,
    inFlightCount: capacity.in_flight_count,
    awaitingHumanMergeCount: capacity.awaiting_human_merge_count,
    escalatedCount: capacity.escalated_count,
    maxActiveBacklogItems: aggregateCap,
    overCapacity: capacity.over_capacity,
    capConflict: aggregateCap !== null && hasAnyCapConflict,
  };

  // Single repository scoped via ?repo=
  if (activeRepo !== null) {
    if (repoSpecs.length === 1) {
      return {
        aggregate: null,
        repos: repoSpecs,
        isEmpty: false,
      };
    }
    if (repoSpecs.length > 1) {
      const matching = repoSpecs.filter((spec) => spec.repo === activeRepo);
      if (matching.length === 1) {
        return {
          aggregate: null,
          repos: matching,
          isEmpty: false,
        };
      }
      return {
        aggregate: {
          id: "aggregate",
          kind: "aggregate",
          label: activeRepo,
          repo: activeRepo,
          linkRepo: activeRepo,
          input: aggregateInput,
          partialCapNote,
        },
        repos: repoSpecs,
        isEmpty: false,
      };
    }
    // Zero repo rows returned: check if summary itself carries data.
    const hasTopLevelData =
      sanitizeCount(capacity.active_conwip) > 0 ||
      sanitizeCount(capacity.escalated_count) > 0 ||
      aggregateCap !== null;
    if (!hasTopLevelData) {
      return { aggregate: null, repos: [], isEmpty: true };
    }
    return {
      aggregate: {
        id: "aggregate",
        kind: "aggregate",
        label: activeRepo,
        repo: activeRepo,
        linkRepo: activeRepo,
        input: aggregateInput,
        partialCapNote,
      },
      repos: [],
      isEmpty: false,
    };
  }

  // All repositories mode
  if (repoSpecs.length > 1) {
    return {
      aggregate: {
        id: "aggregate",
        kind: "aggregate",
        label: `All repositories (${formatCount(repoSpecs.length)} repos)`,
        repo: null,
        linkRepo: null,
        input: aggregateInput,
        partialCapNote,
      },
      repos: repoSpecs,
      isEmpty: false,
    };
  }

  if (repoSpecs.length === 1) {
    return {
      aggregate: null,
      repos: repoSpecs,
      isEmpty: false,
    };
  }

  const hasTopLevelData =
    sanitizeCount(capacity.active_conwip) > 0 ||
    sanitizeCount(capacity.escalated_count) > 0 ||
    aggregateCap !== null;
  if (!hasTopLevelData) {
    return { aggregate: null, repos: [], isEmpty: true };
  }

  return {
    aggregate: {
      id: "aggregate",
      kind: "aggregate",
      label: "All repositories",
      repo: null,
      linkRepo: null,
      input: aggregateInput,
      partialCapNote,
    },
    repos: [],
    isEmpty: false,
  };
}
