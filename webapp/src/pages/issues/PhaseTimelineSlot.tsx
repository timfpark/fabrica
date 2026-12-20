import { useMemo, useState } from "react";
import { summarizePhaseSpans } from "../../charts/phaseGanttGeometry";
import { PhaseGanttTimeline } from "../../charts/PhaseGanttTimeline";
import type { PhaseGanttTimelineProps } from "../../charts/PhaseGanttTimeline";
import { KeyValueList, Panel } from "../../components";
import {
  formatDurationMs,
  formatLoopLabel,
  formatPercent,
} from "../../lib/format";
import { formatCount } from "../agents/agentHelpers";
import { prReclaimWaits } from "./issueHelpers";
import type { IssueLifecycleSummary } from "./issueHelpers";
import styles from "./PhaseTimelineSlot.module.css";

export interface PhaseTimelineSlotProps extends Pick<
  PhaseGanttTimelineProps,
  "phaseSpans" | "entries" | "loopCycles" | "onActiveSelectionChange"
> {
  readonly summary: IssueLifecycleSummary;
  readonly postEscalationRequeueMs: number | undefined;
}

function loopCount(count: number | undefined, kind: "cycle" | "retry") {
  if (count === undefined) return "Count not recorded";
  const plural = kind === "cycle" ? "cycles" : "retries";
  return `${formatCount(count)} ${count === 1 ? kind : plural}`;
}

function passDuration(ms: number | undefined) {
  return ms === undefined ? "Not recorded" : formatDurationMs(ms);
}

function CycleAttribution({
  summary,
}: {
  readonly summary: IssueLifecycleSummary;
}) {
  const {
    cycle_time_ms: cycle,
    first_pass_ms: first,
    backward_loop_ms: backward,
    intra_phase_loop_ms: retry,
    loop_breakdown: loops,
  } = summary;
  if (
    summary.has_runner_telemetry === false ||
    (first === undefined && backward === undefined && retry === undefined)
  ) {
    return <p>Cycle attribution unavailable: no pass telemetry recorded.</p>;
  }
  const share =
    cycle === 0
      ? "No cycle time elapsed"
      : cycle == null || backward === undefined
        ? "Cycle share unavailable"
        : `${formatPercent(backward / cycle)} of cycle time`;

  return (
    <section aria-label="Cycle time attribution">
      <KeyValueList
        items={[
          {
            label: "First-pass time",
            value: passDuration(first),
          },
          {
            label: "Backward loop time",
            value: `${passDuration(backward)} · ${share} · ${loopCount(summary.backward_loop_cycles, "cycle")}`,
          },
          {
            label: "Intra-phase retry time",
            value: `${passDuration(retry)} · ${loopCount(summary.intra_phase_loop_cycles, "retry")}`,
          },
        ]}
      />
      {loops && loops.length > 0 && (
        <p>
          {loops
            .map(
              (loop) =>
                `${formatLoopLabel(loop.loop_id)}: ${formatDurationMs(loop.wall_clock_ms)} (${loopCount(loop.cycles, loop.kind === "backward" ? "cycle" : "retry")})`,
            )
            .join(" · ")}
        </p>
      )}
      {summary.intra_phase_loop_cycles ? (
        <p>
          Retry details include nested retries. Time spent on a nested retry is
          counted only in the backward loop.
        </p>
      ) : null}
    </section>
  );
}

/**
 * Wall-clock phase-span Gantt timeline, docked span detail inspector, and
 * companion span table on `/issues/{n}`.
 */
export function PhaseTimelineSlot({
  phaseSpans,
  summary,
  postEscalationRequeueMs,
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
  const waits = useMemo(
    () => prReclaimWaits(timelineProps.entries ?? []),
    [timelineProps.entries],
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
        <div className={styles["explanations"]}>
          <CycleAttribution summary={summary} />
          <section aria-label="Agent resumption delays">
            <KeyValueList
              items={[
                {
                  label: "Tier 1 PR reclaim waits",
                  value:
                    waits.size === 0
                      ? "Not observed"
                      : Array.from(
                          waits,
                          ([trigger, samples]) =>
                            `${trigger}: ${samples.map(formatDurationMs).join(", ")}`,
                        ).join(" · "),
                },
                {
                  label: "Tier 3 post-escalation requeue",
                  value:
                    postEscalationRequeueMs !== undefined &&
                    postEscalationRequeueMs > 0
                      ? `${formatDurationMs(postEscalationRequeueMs)} of unattributed gaps after the last human blocker cleared`
                      : "Not observed",
                },
              ]}
            />
            <p>
              Resumption waits can overlap. They explain existing time, not
              additional time or peer-review queue wait.
            </p>
          </section>
        </div>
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
