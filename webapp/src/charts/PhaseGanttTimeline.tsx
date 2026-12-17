import { useEffect, useId, useMemo, useState } from "react";
import type { KeyboardEvent } from "react";
import { DataTable, dataTableClasses, StateNotice } from "../components";
import { cx } from "../lib/cx";
import {
  formatCompactUtc,
  formatDurationMs,
  formatPercent,
  formatStageLabel,
} from "../lib/format";
import { computePhaseGanttLayout } from "./phaseGanttGeometry";
import type {
  LoopCycle,
  PhaseGanttBar,
  PhaseGanttGapContext,
  PhaseGanttSelection,
  PhaseSpan,
  TimelineEntry,
} from "./phaseGanttGeometry";
import type { PhaseBucket } from "./phaseWaitGeometry";
import styles from "./PhaseGanttTimeline.module.css";

export interface PhaseGanttTimelineProps {
  readonly phaseSpans: ReadonlyArray<PhaseSpan>;
  readonly entries?: ReadonlyArray<TimelineEntry>;
  readonly loopCycles?: readonly LoopCycle[];
  readonly onActiveSelectionChange?: (
    selection: PhaseGanttSelection | null,
  ) => void;
  readonly traceId?: string;
  readonly showMinorGaps?: boolean;
  readonly onShowMinorGapsChange?: (show: boolean) => void;
}

const EMPTY_ENTRIES: readonly TimelineEntry[] = [];
const EMPTY_CYCLES: readonly LoopCycle[] = [];
const PASS_LABELS = {
  pre_claim: "Pre-claim",
  first_pass: "First pass",
  backward_loop: "Backward loop",
  intra_phase_loop: "Intra-phase retry",
};

function loopLabel(loopId: string): string {
  switch (loopId) {
    case "review_feedback":
      return "Review feedback";
    case "ci_fix":
      return "CI repair";
    case "conflict_resolution":
      return "Conflict resolution";
    case "local_check_retry":
      return "Local check retry";
    default:
      return loopId;
  }
}

function passLabel({
  passKind,
  loopId,
  loopCycle,
}: PhaseGanttSelection): string {
  const pass = passKind === null ? "Pass not recorded" : PASS_LABELS[passKind];
  if (loopId === null) return pass;
  const name = loopLabel(loopId);
  const number = loopCycle === null ? "" : ` #${loopCycle}`;
  return `${pass} · ${name}${number}${name === loopId ? "" : ` (${loopId})`}`;
}

function loopClass(loopId: string): string | undefined {
  if (loopId === "ci_fix") return styles["ciRepair"];
  if (loopId === "conflict_resolution") return styles["conflict"];
  return undefined;
}

const BUCKET_CLASS_MAP: Readonly<Record<PhaseBucket, string | undefined>> = {
  pre_claim_triage_wait: styles["phaseTriage"],
  pre_claim_backlog_wait: styles["phaseBacklog"],
  active_agent_execution: styles["phaseExecution"],
  remote_ci_wait: styles["phaseCi"],
  peer_review_queue_wait: styles["phaseReview"],
  human_wait: styles["phaseHuman"],
  unattributed_gap: styles["phaseGap"],
};

function formatGapAdjacentSummary(
  gapContext: PhaseGanttGapContext,
): { readonly label: string; readonly text: string } | null {
  const { prevPhaseLabel, nextPhaseLabel } = gapContext;
  if (prevPhaseLabel !== null && nextPhaseLabel !== null) {
    return {
      label: "Between:",
      text: `${prevPhaseLabel} → ${nextPhaseLabel}`,
    };
  }
  if (prevPhaseLabel !== null) {
    return { label: "After:", text: prevPhaseLabel };
  }
  if (nextPhaseLabel !== null) {
    return { label: "Before:", text: nextPhaseLabel };
  }
  return null;
}

function formatBarTitle(bar: PhaseGanttBar): string {
  const phaseSummary =
    bar.stageLabel !== null ? `${bar.label} (${bar.stageLabel})` : bar.label;
  const parts = [
    `Span #${bar.index + 1}: ${phaseSummary}`,
    passLabel(bar),
    `${formatDurationMs(bar.durationMs)} (${formatPercent(bar.share)})`,
    `${formatCompactUtc(bar.startAt)} → ${formatCompactUtc(bar.endAt)}`,
  ];
  if (bar.gapContext !== null) {
    const adjacent = formatGapAdjacentSummary(bar.gapContext);
    if (adjacent !== null) {
      parts.push(`${adjacent.label} ${adjacent.text}`);
    }
  }
  if (bar.isHumanPause && bar.pauseReasons.length > 0) {
    parts.push(`Human pause: ${bar.pauseReasons.join(", ")}`);
  }
  if (bar.agents.length > 0) {
    parts.push(`Agents: ${bar.agents.join(", ")}`);
  }
  return parts.join(" · ");
}

export function PhaseGanttTimeline(props: PhaseGanttTimelineProps) {
  return <TraceTimeline key={props.traceId} {...props} />;
}

function TraceTimeline({
  phaseSpans,
  entries = EMPTY_ENTRIES,
  loopCycles = EMPTY_CYCLES,
  onActiveSelectionChange,
  traceId,
  showMinorGaps,
  onShowMinorGapsChange,
}: PhaseGanttTimelineProps) {
  const minorGapSummaryId = useId();
  const [internalShowMinorGaps, setInternalShowMinorGaps] = useState(false);
  const effectiveShowMinorGaps = showMinorGaps ?? internalShowMinorGaps;

  const layout = useMemo(
    () =>
      computePhaseGanttLayout(phaseSpans, entries, {
        loopCycles,
        hideMinorUnattributedGaps: !effectiveShowMinorGaps,
      }),
    [phaseSpans, entries, loopCycles, effectiveShowMinorGaps],
  );

  const [previewId, setPreviewId] = useState<string | null>(null);
  const [pinnedId, setPinnedId] = useState<string | null>(null);
  const targets = useMemo(
    () =>
      new Map(
        [...layout.bars, ...layout.cycles].map((target) => [target.id, target]),
      ),
    [layout],
  );
  const active =
    targets.get(previewId ?? "") ?? targets.get(pinnedId ?? "") ?? null;
  const activeBar = active?.kind === "span" ? active : null;
  const activeCycle = active?.kind === "cycle" ? active : null;
  useEffect(() => {
    onActiveSelectionChange?.(active);
  }, [active, onActiveSelectionChange]);

  function highlights(bar: PhaseGanttBar): boolean {
    return (
      activeBar?.id === bar.id ||
      (activeCycle !== null &&
        activeCycle.passKind === bar.passKind &&
        activeCycle.loopId === bar.loopId &&
        activeCycle.loopCycle === bar.loopCycle)
    );
  }

  const svgAriaLabel = useMemo(() => {
    if (layout.totalSpanCount === 0) {
      return "Horizontal wall-clock phase-span timeline: no phase spans recorded";
    }
    const visibleCount = layout.bars.length;
    const spanWord = visibleCount === 1 ? "span" : "spans";
    const hiddenSummary =
      layout.hiddenMinorGapCount > 0
        ? ` (${layout.hiddenMinorGapCount} minor unattributed ${layout.hiddenMinorGapCount === 1 ? "gap" : "gaps"} under 1 minute hidden)`
        : "";
    const pauseSummary =
      layout.humanPauseCount > 0
        ? `, ${layout.humanPauseCount} human ${layout.humanPauseCount === 1 ? "pause" : "pauses"} totaling ${formatDurationMs(layout.humanPauseDurationMs)}`
        : "";
    const handoffSummary =
      layout.handoffs.length > 0
        ? `, ${layout.handoffs.length} multi-agent ${layout.handoffs.length === 1 ? "handoff" : "handoffs"}`
        : "";
    return `Horizontal wall-clock phase-span timeline with ${visibleCount} ${spanWord}${hiddenSummary} across ${formatDurationMs(layout.totalWallClockMs)}${pauseSummary}${handoffSummary}`;
  }, [layout]);

  function handleTogglePin(id: string): void {
    setPinnedId((current) => (current === id ? null : id));
  }

  function svgControl(id: string, label: string) {
    return {
      role: "button",
      tabIndex: 0,
      "aria-label": label,
      "aria-pressed": pinnedId === id,
      onMouseEnter: () => setPreviewId(id),
      onMouseLeave: () => setPreviewId(null),
      onFocus: () => setPreviewId(id),
      onBlur: () => setPreviewId(null),
      onClick: () => handleTogglePin(id),
      onKeyDown: (event: KeyboardEvent<SVGElement>) => {
        if (event.key === "Enter" || event.key === " ") {
          event.preventDefault();
          if (!event.repeat) handleTogglePin(id);
        }
      },
    };
  }

  function handleToggleMinorGaps(): void {
    const nextShow = !effectiveShowMinorGaps;
    if (!nextShow) {
      const pinned = targets.get(pinnedId ?? "");
      if (pinned?.kind === "span" && pinned.isMinorGap) setPinnedId(null);
      if (activeBar?.isMinorGap) setPreviewId(null);
    }
    if (showMinorGaps === undefined) {
      setInternalShowMinorGaps(nextShow);
    }
    onShowMinorGapsChange?.(nextShow);
  }

  if (layout.totalSpanCount === 0) {
    return (
      <StateNotice
        kind="empty"
        title="No phase spans computed yet"
        description="Wall-clock phase spans will appear as runner stages and reconciled GitHub milestones accumulate."
      />
    );
  }

  const startTick = layout.ticks[0];
  const endTick = layout.ticks[layout.ticks.length - 1];
  const loopLegend = new Map(
    layout.cycles.map((cycle) => [cycle.loopId, cycle.passKind]),
  );
  const retryY = layout.barY + layout.barHeight + 12;
  const clearPin =
    active !== null && pinnedId === active.id ? (
      <button
        type="button"
        className={styles["clearPinButton"]}
        onClick={() => setPinnedId(null)}
      >
        Clear selection
      </button>
    ) : null;
  const activeGapAdjacent =
    activeBar?.gapContext !== null && activeBar?.gapContext !== undefined
      ? formatGapAdjacentSummary(activeBar.gapContext)
      : null;
  const hasActiveMetaRow =
    activeBar !== null &&
    (activeBar.isHumanPause ||
      activeBar.agents.length > 0 ||
      activeBar.handoffs.length > 0 ||
      activeBar.compressed);

  return (
    <div className={styles["container"]} data-testid="phase-gantt-timeline">
      <div className={styles["chartWrap"]}>
        <div className={styles["svgFrame"]}>
          <svg
            className={styles["svg"]}
            viewBox={`0 0 ${layout.viewBoxWidth} ${layout.viewBoxHeight}`}
            preserveAspectRatio="none"
            // oxlint-disable-next-line jsx-a11y/prefer-tag-over-role -- SVG needs group semantics to expose its focusable shapes (ADR 0009).
            role="group"
            aria-label={svgAriaLabel}
          >
            {/* Background wall-clock track */}
            <rect
              x={0}
              y={layout.barY}
              width={layout.viewBoxWidth}
              height={layout.barHeight}
              rx={4}
              ry={4}
              className={styles["track"]}
            />

            {/* Subtle vertical time-axis gridlines */}
            {layout.ticks.slice(1, -1).map((tick) => (
              <line
                key={`grid-${tick.index}`}
                x1={tick.x}
                y1={4}
                x2={tick.x}
                y2={layout.viewBoxHeight - 4}
                className={styles["gridLine"]}
              />
            ))}

            {/* Human-pause highlight bands */}
            {layout.bars
              .filter((bar) => bar.isHumanPause)
              .map((bar) => (
                <rect
                  key={`pause-band-${bar.id}`}
                  x={bar.x}
                  y={layout.barY - 10}
                  width={bar.width}
                  height={layout.barHeight + 20}
                  rx={3}
                  ry={3}
                  className={styles["humanPauseBand"]}
                  data-testid={`gantt-human-pause-band-${bar.index}`}
                />
              ))}

            {layout.bars.map((bar) =>
              bar.passKind === "backward_loop" ? (
                <rect
                  key={`backdrop-${bar.id}`}
                  x={bar.x}
                  y={layout.barY - 6}
                  width={bar.width}
                  height={layout.barHeight + 12}
                  className={styles["loopBackdrop"]}
                  aria-hidden="true"
                />
              ) : bar.passKind === "intra_phase_loop" &&
                (bar.loopId === null || bar.loopCycle === null) ? (
                <rect
                  key={`retry-${bar.id}`}
                  x={bar.x}
                  y={retryY}
                  width={bar.width}
                  height={10}
                  rx={2}
                  className={styles["retryBand"]}
                  aria-hidden="true"
                />
              ) : null,
            )}

            {layout.bars.map((bar) => {
              const isSelected = highlights(bar);
              const title = formatBarTitle(bar);
              return (
                <rect
                  key={bar.id}
                  x={bar.x}
                  y={layout.barY}
                  width={bar.width}
                  height={layout.barHeight}
                  rx={2}
                  ry={2}
                  data-testid={`gantt-bar-${bar.index}`}
                  data-pass-kind={bar.passKind}
                  className={cx(
                    styles["bar"],
                    BUCKET_CLASS_MAP[bar.bucket],
                    bar.isHumanPause && styles["barHumanPause"],
                    bar.passKind === "backward_loop" && styles["barBackward"],
                    active !== null && !isSelected && styles["barDimmed"],
                    isSelected && styles["barActive"],
                  )}
                  {...svgControl(bar.id, title)}
                >
                  <title>{title}</title>
                </rect>
              );
            })}

            {/* Span boundary dividers */}
            {layout.bars.slice(1).map((bar) => (
              <line
                key={`divider-${bar.id}`}
                x1={bar.x}
                y1={layout.barY}
                x2={bar.x}
                y2={layout.barY + layout.barHeight}
                className={styles["divider"]}
              />
            ))}

            {/* Multi-agent handoff markers */}
            {layout.handoffs.map((handoff) => {
              const clampedX = Math.min(
                layout.viewBoxWidth - 4,
                Math.max(4, handoff.x),
              );
              const y = layout.barY - 10;
              const diamondPoints = `${clampedX},${y - 6} ${clampedX + 5},${y} ${clampedX},${y + 6} ${clampedX - 5},${y}`;
              const handoffTitle = `${handoff.label}: ${handoff.fromAgent} → ${handoff.toAgent} (${handoff.event}) at ${formatCompactUtc(handoff.ts)}`;
              return (
                <g
                  key={handoff.id}
                  data-testid={`gantt-handoff-marker-${handoff.id}`}
                >
                  <line
                    x1={clampedX}
                    y1={y + 6}
                    x2={clampedX}
                    y2={layout.barY + layout.barHeight + 6}
                    className={styles["handoffLine"]}
                  />
                  <polygon
                    points={diamondPoints}
                    className={styles["handoffMarker"]}
                  >
                    <title>{handoffTitle}</title>
                  </polygon>
                </g>
              );
            })}

            {layout.cycles.map((cycle) => {
              const label = passLabel(cycle);
              const control = svgControl(cycle.id, label);
              return cycle.passKind === "backward_loop" ? (
                <path
                  key={cycle.id}
                  d={`M${cycle.x},16 V5 h${cycle.width} V16`}
                  className={cx(styles["bracket"], loopClass(cycle.loopId))}
                  {...control}
                >
                  <title>{label}</title>
                </path>
              ) : (
                <rect
                  key={cycle.id}
                  x={cycle.x}
                  y={retryY}
                  width={cycle.width}
                  height={10}
                  rx={2}
                  className={styles["retryBand"]}
                  {...control}
                >
                  <title>{label}</title>
                </rect>
              );
            })}
          </svg>

          {/* HTML wall-clock axis summary */}
          <div className={styles["axisRow"]} data-testid="phase-gantt-axis">
            <span>{startTick?.label ?? "—"}</span>
            <span className={styles["axisSummary"]}>
              <span>{`Wall-clock: ${formatDurationMs(layout.totalWallClockMs)}`}</span>
              {layout.hasDynamicRangeCompression ? (
                <span className={styles["compressionNote"]}>
                  Short spans expanded for inspectability
                </span>
              ) : null}
            </span>
            <span>{endTick?.label ?? "—"}</span>
          </div>
        </div>

        {/* HTML legend */}
        <ul className={styles["legend"]} aria-label="Phase timeline legend">
          {layout.presentBuckets.map((entry) => (
            <li key={entry.bucket} className={styles["legendItem"]}>
              <span
                className={cx(styles["swatch"], BUCKET_CLASS_MAP[entry.bucket])}
                aria-hidden="true"
              />
              <span>{entry.shortLabel}</span>
              <span className={styles["legendValue"]}>
                {formatDurationMs(entry.totalDurationMs)}
              </span>
            </li>
          ))}
          {Array.from(loopLegend, ([loopId, passKind]) => (
            <li key={`loop-${loopId}`} className={styles["legendItem"]}>
              <span
                className={
                  passKind === "backward_loop"
                    ? cx(styles["swatchBracket"], loopClass(loopId))
                    : styles["swatchRetry"]
                }
                aria-hidden="true"
              />
              {loopLabel(loopId)}
            </li>
          ))}
          {layout.humanPauseCount > 0 ? (
            <li className={styles["legendItem"]}>
              <span className={styles["swatchHumanPause"]} aria-hidden="true" />
              <span>Human pause</span>
            </li>
          ) : null}
          {layout.handoffs.length > 0 ? (
            <li className={styles["legendItem"]}>
              <span className={styles["swatchHandoff"]} aria-hidden="true" />
              <span>Multi-agent handoff</span>
            </li>
          ) : null}
        </ul>

        {/* HTML multi-agent handoff summary strip */}
        {layout.handoffs.length > 0 ? (
          <div
            className={styles["handoffStrip"]}
            data-testid="phase-gantt-handoffs"
          >
            <span className={styles["handoffStripTitle"]}>
              {`Multi-agent handoffs (${layout.handoffs.length})`}
            </span>
            <ul className={styles["handoffList"]}>
              {layout.handoffs.map((handoff) => (
                <li key={handoff.id} className={styles["handoffItem"]}>
                  <span>{handoff.label}</span>
                  <span className={styles["monoText"]}>
                    {`${handoff.fromAgent} → ${handoff.toAgent}`}
                  </span>
                  <span className={styles["monoText"]}>
                    {formatCompactUtc(handoff.ts)}
                  </span>
                </li>
              ))}
            </ul>
          </div>
        ) : null}
      </div>

      {/* Minor unattributed gap (< 1m) opt-in toggle */}
      {layout.minorGapCount > 0 ? (
        <div
          className={styles["minorGapControls"]}
          data-testid="phase-gantt-minor-gap-controls"
        >
          <button
            type="button"
            className={cx(
              styles["minorGapToggleButton"],
              effectiveShowMinorGaps && styles["minorGapToggleButtonActive"],
            )}
            aria-pressed={effectiveShowMinorGaps}
            aria-describedby={minorGapSummaryId}
            data-testid="phase-gantt-minor-gap-toggle"
            onClick={handleToggleMinorGaps}
          >
            Show minor gaps (&lt; 1m)
          </button>
          <span
            id={minorGapSummaryId}
            className={styles["minorGapSummary"]}
            data-testid="phase-gantt-minor-gap-summary"
          >
            {effectiveShowMinorGaps
              ? `${layout.minorGapCount} shown · ${formatDurationMs(layout.minorGapDurationMs)}`
              : `${layout.minorGapCount} hidden · ${formatDurationMs(layout.minorGapDurationMs)}`}
          </span>
        </div>
      ) : null}

      {/* Companion clickable tabular span list */}
      {layout.bars.length === 0 && layout.hiddenMinorGapCount > 0 ? (
        <StateNotice
          kind="empty"
          title="All phase spans are minor unattributed gaps (< 1m)"
          description={`${layout.hiddenMinorGapCount} minor ${layout.hiddenMinorGapCount === 1 ? "gap" : "gaps"} totaling ${formatDurationMs(layout.hiddenMinorGapDurationMs)} ${layout.hiddenMinorGapCount === 1 ? "is" : "are"} hidden by default. Use "Show minor gaps (< 1m)" above to inspect them.`}
        />
      ) : (
        <DataTable caption="Wall-clock phase spans">
          <thead>
            <tr>
              <th scope="col" className={dataTableClasses.numeric}>
                #
              </th>
              <th scope="col">Phase</th>
              <th scope="col">Stage</th>
              <th scope="col">Window (UTC)</th>
              <th scope="col" className={dataTableClasses.numeric}>
                Duration
              </th>
              <th scope="col" className={dataTableClasses.numeric}>
                Share
              </th>
              <th scope="col">Pass</th>
              <th scope="col">Signals</th>
            </tr>
          </thead>
          <tbody>
            {layout.bars.map((bar) => {
              const isActive = highlights(bar);
              const isPinned = pinnedId === bar.id;
              return (
                <tr
                  key={bar.id}
                  className={cx(
                    styles["spanRow"],
                    isActive && styles["spanRowActive"],
                  )}
                  data-testid={`gantt-table-row-${bar.index}`}
                  onMouseEnter={() => setPreviewId(bar.id)}
                  onMouseLeave={() => setPreviewId(null)}
                  onClick={() => handleTogglePin(bar.id)}
                >
                  <td className={dataTableClasses.numeric}>{bar.index + 1}</td>
                  <td>
                    <button
                      type="button"
                      className={styles["spanSelectButton"]}
                      aria-label={
                        bar.stageLabel !== null
                          ? `Inspect span #${bar.index + 1}: ${bar.label} (${bar.stageLabel})`
                          : `Inspect span #${bar.index + 1}: ${bar.label}`
                      }
                      aria-pressed={isPinned}
                      onFocus={() => setPreviewId(bar.id)}
                      onBlur={() => setPreviewId(null)}
                      onClick={(event) => {
                        event.stopPropagation();
                        handleTogglePin(bar.id);
                      }}
                    >
                      <span
                        className={cx(
                          styles["swatch"],
                          BUCKET_CLASS_MAP[bar.bucket],
                        )}
                        aria-hidden="true"
                      />
                      <span>{bar.label}</span>
                    </button>
                  </td>
                  <td>
                    {bar.stageLabel !== null ? (
                      <span className={styles["stagePill"]}>
                        {bar.stageLabel}
                      </span>
                    ) : (
                      <span className={styles["inspectorHint"]}>—</span>
                    )}
                  </td>
                  <td className={styles["monoText"]}>
                    {`${formatCompactUtc(bar.startAt)} → ${formatCompactUtc(bar.endAt)}`}
                  </td>
                  <td className={dataTableClasses.numeric}>
                    {formatDurationMs(bar.durationMs)}
                  </td>
                  <td className={dataTableClasses.numeric}>
                    {formatPercent(bar.share)}
                  </td>
                  <td>{passLabel(bar)}</td>
                  <td>
                    <div className={styles["signalsCell"]}>
                      {bar.isHumanPause
                        ? bar.pauseReasons.map((reason) => (
                            <span key={reason} className={styles["pausePill"]}>
                              {reason}
                            </span>
                          ))
                        : null}
                      {bar.agents.map((agent) => (
                        <span key={agent} className={styles["agentPill"]}>
                          {agent}
                        </span>
                      ))}
                      {bar.handoffs.map((handoff) => (
                        <span
                          key={handoff.id}
                          className={styles["handoffPill"]}
                        >
                          {handoff.label}
                        </span>
                      ))}
                      {!bar.isHumanPause &&
                      bar.agents.length === 0 &&
                      bar.handoffs.length === 0 ? (
                        <span className={styles["inspectorHint"]}>—</span>
                      ) : null}
                    </div>
                  </td>
                </tr>
              );
            })}
          </tbody>
        </DataTable>
      )}

      {/* Keep expanding details below all hover targets so rows stay under the pointer. */}
      <div
        className={styles["inspector"]}
        aria-live="polite"
        data-testid="phase-gantt-inspector"
      >
        {activeCycle !== null ? (
          <>
            <div className={styles["inspectorHeader"]}>
              <span className={styles["inspectorTitle"]}>
                {passLabel(activeCycle)}
              </span>
              <div className={styles["inspectorMetrics"]}>
                <span>{`Duration ${formatDurationMs(activeCycle.durationMs)}`}</span>
                <span>{`${formatCompactUtc(activeCycle.startAt)} → ${formatCompactUtc(activeCycle.endAt)}`}</span>
                {clearPin}
              </div>
            </div>
            <div className={styles["inspectorMetaRow"]}>
              <span>{`Stages: ${activeCycle.stages.map((stage) => formatStageLabel(stage)).join(", ") || "—"}`}</span>
              <span>{`Agents: ${activeCycle.agents.join(", ") || "—"}`}</span>
            </div>
          </>
        ) : activeBar !== null ? (
          <>
            <div className={styles["inspectorHeader"]}>
              <span className={styles["inspectorTitle"]}>
                <span
                  className={cx(
                    styles["swatch"],
                    BUCKET_CLASS_MAP[activeBar.bucket],
                  )}
                  aria-hidden="true"
                />
                {`Span #${activeBar.index + 1} · ${activeBar.label}`}
                <span>{passLabel(activeBar)}</span>
                {activeBar.stageLabel !== null ? (
                  <span className={styles["stagePill"]}>
                    {activeBar.stageLabel}
                  </span>
                ) : null}
              </span>
              <div className={styles["inspectorMetrics"]}>
                <span>{`Duration ${formatDurationMs(activeBar.durationMs)} (${formatPercent(activeBar.share)})`}</span>
                <span>{`${formatCompactUtc(activeBar.startAt)} → ${formatCompactUtc(activeBar.endAt)}`}</span>
                {clearPin}
              </div>
            </div>
            {hasActiveMetaRow ? (
              <div className={styles["inspectorMetaRow"]}>
                {activeBar.isHumanPause ? (
                  <>
                    {activeBar.pauseReasons.map((reason) => (
                      <span key={reason} className={styles["pausePill"]}>
                        {`Human pause: ${reason}`}
                      </span>
                    ))}
                  </>
                ) : null}
                {activeBar.agents.map((agent) => (
                  <span key={agent} className={styles["agentPill"]}>
                    {agent}
                  </span>
                ))}
                {activeBar.handoffs.map((handoff) => (
                  <span key={handoff.id} className={styles["handoffPill"]}>
                    {`${handoff.label}: ${handoff.fromAgent} → ${handoff.toAgent}`}
                  </span>
                ))}
                {activeBar.compressed ? (
                  <span className={styles["inspectorHint"]}>
                    Bar expanded to minimum clickable width
                  </span>
                ) : null}
              </div>
            ) : null}
            {activeBar.gapContext !== null ? (
              <div
                className={styles["gapDiagnostics"]}
                data-testid="phase-gantt-gap-diagnostics"
              >
                {activeGapAdjacent !== null ? (
                  <div className={styles["gapAdjacentRow"]}>
                    <span className={styles["gapDiagnosticsLabel"]}>
                      {`${activeGapAdjacent.label} `}
                    </span>
                    <span>{activeGapAdjacent.text}</span>
                  </div>
                ) : null}
                <div className={styles["gapBoundaryRow"]}>
                  <span className={styles["gapDiagnosticsLabel"]}>
                    {"Boundary events (±1s): "}
                  </span>
                  {activeBar.gapContext.boundaryEvents.length > 0 ? (
                    <ul
                      className={styles["boundaryEventList"]}
                      aria-label="Boundary events around unattributed gap"
                    >
                      {activeBar.gapContext.boundaryEvents.map((ev, idx) => (
                        <li
                          key={`${ev.ts}-${ev.source}-${ev.event}-${idx}`}
                          className={styles["boundaryEventItem"]}
                        >
                          <span className={styles["boundaryEventName"]}>
                            {ev.event}
                          </span>
                          {ev.actor !== null ? (
                            <span className={styles["boundaryEventActor"]}>
                              {` · ${ev.actor}`}
                            </span>
                          ) : null}
                        </li>
                      ))}
                      {activeBar.gapContext.totalBoundaryEventCount >
                      activeBar.gapContext.boundaryEvents.length ? (
                        <li className={styles["boundaryEventMore"]}>
                          {`+${activeBar.gapContext.totalBoundaryEventCount - activeBar.gapContext.boundaryEvents.length} more`}
                        </li>
                      ) : null}
                    </ul>
                  ) : (
                    <span className={styles["inspectorHint"]}>
                      No non-heartbeat events recorded within ±1s
                    </span>
                  )}
                </div>
              </div>
            ) : null}
          </>
        ) : (
          <div className={styles["inspectorHeader"]}>
            <span className={styles["inspectorTitle"]}>
              {layout.hiddenMinorGapCount > 0
                ? `${layout.bars.length} of ${layout.totalSpanCount} phase ${layout.totalSpanCount === 1 ? "span" : "spans"} shown · ${formatDurationMs(layout.totalSpanDurationMs)} total coverage`
                : `${layout.bars.length} phase ${layout.bars.length === 1 ? "span" : "spans"} · ${formatDurationMs(layout.totalSpanDurationMs)} total coverage`}
            </span>
            <div className={styles["inspectorMetrics"]}>
              {traceId !== undefined && traceId.length > 0 ? (
                <span>{traceId}</span>
              ) : null}
              {layout.humanPauseCount > 0 ? (
                <span>
                  {`${layout.humanPauseCount} human ${layout.humanPauseCount === 1 ? "pause" : "pauses"} (${formatDurationMs(layout.humanPauseDurationMs)})`}
                </span>
              ) : null}
              {layout.handoffs.length > 0 ? (
                <span>
                  {`${layout.handoffs.length} agent ${layout.handoffs.length === 1 ? "handoff" : "handoffs"}`}
                </span>
              ) : null}
              <span className={styles["inspectorHint"]}>
                {layout.bars.length === 0 && layout.hiddenMinorGapCount > 0
                  ? "Reveal minor gaps to inspect hidden spans"
                  : "Hover, focus, or click a span, cycle, or table row to inspect"}
              </span>
            </div>
          </div>
        )}
      </div>
    </div>
  );
}
