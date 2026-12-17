import { useMemo, useState } from "react";
import { summarizePhaseSpans } from "../../charts/phaseGanttGeometry";
import { PhaseGanttTimeline } from "../../charts/PhaseGanttTimeline";
import type { PhaseGanttTimelineProps } from "../../charts/PhaseGanttTimeline";
import { Panel } from "../../components";
import type { IssueLifecycleSummary } from "./issueHelpers";
import styles from "./PhaseTimelineSlot.module.css";

export interface PhaseTimelineSlotProps extends Pick<
  PhaseGanttTimelineProps,
  "phaseSpans" | "entries" | "loopCycles" | "onActiveSelectionChange"
> {
  readonly summary: IssueLifecycleSummary;
}

/**
 * Wall-clock phase-span Gantt timeline, docked span detail inspector, and
 * companion span table on `/issues/{n}`.
 */
export function PhaseTimelineSlot({
  phaseSpans,
  summary,
  ...timelineProps
}: PhaseTimelineSlotProps) {
  const scopeKey = summary.issue_trace_id;
  const [minorGapsState, setMinorGapsState] = useState<{
    readonly scopeKey: string;
    readonly show: boolean;
  }>({ scopeKey, show: false });

  const showMinorGaps =
    minorGapsState.scopeKey === scopeKey ? minorGapsState.show : false;

  const spanSummary = useMemo(
    () => summarizePhaseSpans(phaseSpans),
    [phaseSpans],
  );

  const hiddenMinorGapCount = showMinorGaps ? 0 : spanSummary.minorGapCount;
  const visibleSpanCount = Math.max(
    0,
    spanSummary.totalCount - hiddenMinorGapCount,
  );
  const spanBadgeText =
    hiddenMinorGapCount > 0
      ? `${visibleSpanCount} of ${spanSummary.totalCount} ${spanSummary.totalCount === 1 ? "span" : "spans"}`
      : `${spanSummary.totalCount} ${spanSummary.totalCount === 1 ? "span" : "spans"}`;

  return (
    <section
      aria-label="Wall-clock phase timeline"
      data-testid="issue-phase-timeline-slot"
    >
      <Panel
        title="Wall-Clock Phase Timeline"
        subtitle="Computed phase spans across triage, backlog, execution, CI, peer review, and human merge"
        actions={
          <span
            className={styles["spanBadge"]}
            data-testid="issue-phase-span-badge"
          >
            {spanBadgeText}
          </span>
        }
      >
        <PhaseGanttTimeline
          phaseSpans={phaseSpans}
          {...timelineProps}
          traceId={summary.issue_trace_id}
          showMinorGaps={showMinorGaps}
          onShowMinorGapsChange={(nextShow) =>
            setMinorGapsState({ scopeKey, show: nextShow })
          }
        />
      </Panel>
    </section>
  );
}
