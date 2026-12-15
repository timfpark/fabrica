import { useId, useMemo, useState } from "react";
import { DataTable, dataTableClasses, StateNotice } from "../components";
import { cx } from "../lib/cx";
import {
  formatCompactUtc,
  formatDurationMs,
  formatPercent,
} from "../lib/format";
import { computePhaseGanttLayout } from "./phaseGanttGeometry";
import type {
  PhaseGanttBar,
  PhaseGanttGapContext,
  PhaseSpan,
  TimelineEntry,
} from "./phaseGanttGeometry";
import type { PhaseBucket } from "./phaseWaitGeometry";
import styles from "./PhaseGanttTimeline.module.css";

export interface PhaseGanttTimelineProps {
  readonly phaseSpans: ReadonlyArray<PhaseSpan>;
  readonly entries?: ReadonlyArray<TimelineEntry>;
  readonly traceId?: string;
  readonly showMinorGaps?: boolean;
  readonly onShowMinorGapsChange?: (show: boolean) => void;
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

export function PhaseGanttTimeline({
  phaseSpans,
  entries = [],
  traceId,
  showMinorGaps,
  onShowMinorGapsChange,
}: PhaseGanttTimelineProps) {
  const scopeKey = traceId ?? "";
  const minorGapSummaryId = useId();

  const [internalMinorGapsState, setInternalMinorGapsState] = useState<{
    readonly scopeKey: string;
    readonly show: boolean;
  }>({ scopeKey, show: false });

  const effectiveShowMinorGaps =
    showMinorGaps ??
    (internalMinorGapsState.scopeKey === scopeKey
      ? internalMinorGapsState.show
      : false);

  const layout = useMemo(
    () =>
      computePhaseGanttLayout(phaseSpans, entries, {
        hideMinorUnattributedGaps: !effectiveShowMinorGaps,
      }),
    [phaseSpans, entries, effectiveShowMinorGaps],
  );

  const [hoveredSpanState, setHoveredSpanState] = useState<{
    readonly scopeKey: string;
    readonly spanId: string | null;
  }>({ scopeKey, spanId: null });
  const [pinnedSpanState, setPinnedSpanState] = useState<{
    readonly scopeKey: string;
    readonly spanId: string | null;
  }>({ scopeKey, spanId: null });

  const hoveredSpanId =
    hoveredSpanState.scopeKey === scopeKey ? hoveredSpanState.spanId : null;
  const pinnedSpanId =
    pinnedSpanState.scopeKey === scopeKey ? pinnedSpanState.spanId : null;

  function setHoveredSpanId(spanId: string | null): void {
    setHoveredSpanState({ scopeKey, spanId });
  }

  function setPinnedSpanId(
    updater: string | null | ((current: string | null) => string | null),
  ): void {
    setPinnedSpanState((prev) => {
      const current = prev.scopeKey === scopeKey ? prev.spanId : null;
      const next = typeof updater === "function" ? updater(current) : updater;
      return { scopeKey, spanId: next };
    });
  }

  const activeSpanId = hoveredSpanId ?? pinnedSpanId;
  const activeBar =
    activeSpanId !== null
      ? (layout.bars.find((bar) => bar.id === activeSpanId) ?? null)
      : null;

  const isPinnedActive =
    pinnedSpanId !== null && layout.bars.some((bar) => bar.id === pinnedSpanId);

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

  function handleTogglePin(spanId: string): void {
    setPinnedSpanId((current) => (current === spanId ? null : spanId));
  }

  function handleToggleMinorGaps(): void {
    const nextShow = !effectiveShowMinorGaps;
    if (!nextShow) {
      setPinnedSpanId((current) => {
        if (current === null) {
          return null;
        }
        const pinnedBar = layout.bars.find((bar) => bar.id === current);
        return pinnedBar !== undefined && pinnedBar.isMinorGap ? null : current;
      });
      setHoveredSpanState((prev) => {
        const current = prev.scopeKey === scopeKey ? prev.spanId : null;
        if (current === null) {
          return { scopeKey, spanId: null };
        }
        const hoveredBar = layout.bars.find((bar) => bar.id === current);
        return {
          scopeKey,
          spanId:
            hoveredBar !== undefined && hoveredBar.isMinorGap ? null : current,
        };
      });
    }
    if (showMinorGaps === undefined) {
      setInternalMinorGapsState({ scopeKey, show: nextShow });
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
            role="img"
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
                  y={2}
                  width={bar.width}
                  height={layout.viewBoxHeight - 4}
                  rx={3}
                  ry={3}
                  className={styles["humanPauseBand"]}
                  data-testid={`gantt-human-pause-band-${bar.index}`}
                />
              ))}

            {/* Phase span bars */}
            {layout.bars.map((bar) => {
              const isSelected = activeBar?.id === bar.id;
              const isDimmed = activeBar !== null && activeBar.id !== bar.id;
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
                  className={cx(
                    styles["bar"],
                    BUCKET_CLASS_MAP[bar.bucket],
                    bar.isHumanPause && styles["barHumanPause"],
                    isDimmed && styles["barDimmed"],
                    isSelected && styles["barActive"],
                  )}
                  onMouseEnter={() => setHoveredSpanId(bar.id)}
                  onMouseLeave={() => setHoveredSpanId(null)}
                  onClick={() => handleTogglePin(bar.id)}
                >
                  <title>{formatBarTitle(bar)}</title>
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
              const diamondPoints = `${clampedX},2 ${clampedX + 5},8 ${clampedX},14 ${clampedX - 5},8`;
              const handoffTitle = `${handoff.label}: ${handoff.fromAgent} → ${handoff.toAgent} (${handoff.event}) at ${formatCompactUtc(handoff.ts)}`;
              return (
                <g
                  key={handoff.id}
                  data-testid={`gantt-handoff-marker-${handoff.id}`}
                >
                  <line
                    x1={clampedX}
                    y1={14}
                    x2={clampedX}
                    y2={layout.viewBoxHeight - 2}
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

        {/* Docked HTML span detail inspector */}
        <div
          className={styles["inspector"]}
          aria-live="polite"
          data-testid="phase-gantt-inspector"
        >
          {activeBar !== null ? (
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
                  {activeBar.stageLabel !== null ? (
                    <span className={styles["stagePill"]}>
                      {activeBar.stageLabel}
                    </span>
                  ) : null}
                </span>
                <div className={styles["inspectorMetrics"]}>
                  <span>{`Duration ${formatDurationMs(activeBar.durationMs)} (${formatPercent(activeBar.share)})`}</span>
                  <span>{`${formatCompactUtc(activeBar.startAt)} → ${formatCompactUtc(activeBar.endAt)}`}</span>
                  {isPinnedActive && pinnedSpanId === activeBar.id ? (
                    <button
                      type="button"
                      className={styles["clearPinButton"]}
                      onClick={() => setPinnedSpanId(null)}
                    >
                      Clear selection
                    </button>
                  ) : null}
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
                    : "Hover, focus, or click a span or table row to inspect"}
                </span>
              </div>
            </div>
          )}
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
              <th scope="col">Signals</th>
            </tr>
          </thead>
          <tbody>
            {layout.bars.map((bar) => {
              const isActive = activeBar?.id === bar.id;
              const isPinned = pinnedSpanId === bar.id;
              return (
                <tr
                  key={bar.id}
                  className={cx(
                    styles["spanRow"],
                    isActive && styles["spanRowActive"],
                  )}
                  data-testid={`gantt-table-row-${bar.index}`}
                  onMouseEnter={() => setHoveredSpanId(bar.id)}
                  onMouseLeave={() => setHoveredSpanId(null)}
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
                      onFocus={() => setHoveredSpanId(bar.id)}
                      onBlur={() => setHoveredSpanId(null)}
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
    </div>
  );
}
