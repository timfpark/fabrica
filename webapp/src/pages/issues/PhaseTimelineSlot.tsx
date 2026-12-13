import { PhaseGanttTimeline } from "../../charts/PhaseGanttTimeline";
import { Panel } from "../../components";
import type {
  IssueLifecycleSummary,
  PhaseSpan,
  TimelineEntry,
} from "./issueHelpers";
import styles from "./PhaseTimelineSlot.module.css";

export interface PhaseTimelineSlotProps {
  readonly phaseSpans: ReadonlyArray<PhaseSpan>;
  readonly entries?: ReadonlyArray<TimelineEntry>;
  readonly summary: IssueLifecycleSummary;
}

/**
 * Wall-clock phase-span Gantt timeline, docked span detail inspector, and
 * companion span table on `/issues/{n}`.
 */
export function PhaseTimelineSlot({
  phaseSpans,
  entries = [],
  summary,
}: PhaseTimelineSlotProps) {
  return (
    <section
      aria-label="Wall-clock phase timeline"
      data-testid="issue-phase-timeline-slot"
    >
      <Panel
        title="Wall-Clock Phase Timeline"
        subtitle="Computed phase spans across triage, backlog, execution, CI, peer review, and human merge"
        actions={
          <span className={styles["spanBadge"]}>
            {`${phaseSpans.length} ${phaseSpans.length === 1 ? "span" : "spans"}`}
          </span>
        }
      >
        <PhaseGanttTimeline
          phaseSpans={phaseSpans}
          entries={entries}
          traceId={summary.issue_trace_id}
        />
      </Panel>
    </section>
  );
}
