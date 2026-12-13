import { Panel, StateNotice } from "../../components";
import { formatDurationMs } from "../../lib/format";
import type { IssueLifecycleSummary, PhaseSpan } from "./issueHelpers";
import styles from "./PhaseTimelineSlot.module.css";

export interface PhaseTimelineSlotProps {
  readonly phaseSpans: ReadonlyArray<PhaseSpan>;
  readonly summary: IssueLifecycleSummary;
}

/**
 * Extension slot on `/issues/{n}` reserved for the horizontal wall-clock SVG Gantt
 * phase-span timeline and docked inspector delivered in Issue #166.
 */
export function PhaseTimelineSlot({
  phaseSpans,
  summary,
}: PhaseTimelineSlotProps) {
  const totalSpanMs = phaseSpans.reduce(
    (sum, span) => sum + Math.max(0, span.duration_ms),
    0,
  );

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
        {phaseSpans.length === 0 ? (
          <StateNotice
            kind="empty"
            title="No phase spans computed yet"
            description="Wall-clock phase spans will appear as runner stages and reconciled GitHub milestones accumulate."
          />
        ) : (
          <div className={styles["summaryRow"]}>
            <p className={styles["summaryText"]}>
              {`${phaseSpans.length} phase ${phaseSpans.length === 1 ? "span" : "spans"} recorded (${formatDurationMs(totalSpanMs)} total span coverage) for trace `}
              <span className={styles["traceId"]}>
                {summary.issue_trace_id}
              </span>
              .
            </p>
          </div>
        )}
      </Panel>
    </section>
  );
}
