import { useMemo } from "react";
import { Link } from "react-router";
import { RepoBadge, StateNotice } from "../components";
import { cx } from "../lib/cx";
import {
  buildConwipDisplayPlan,
  buildConwipLinks,
  computeConwipBarLayout,
  formatConwipAriaLabel,
} from "./conwipGeometry";
import type {
  ConwipCapacitySummary,
  ConwipGaugeRowSpec,
  ConwipSegmentKind,
} from "./conwipGeometry";
import styles from "./ConwipCapacityBar.module.css";

export interface ConwipCapacityBarProps {
  readonly capacity: ConwipCapacitySummary;
  readonly activeRepo: string | null;
}

const SEGMENT_CLASS_MAP: Readonly<
  Record<ConwipSegmentKind, string | undefined>
> = {
  in_flight: styles["segmentInFlight"],
  awaiting_human_merge: styles["segmentHumanMerge"],
  free: styles["segmentFree"],
};

const COUNT_FORMATTER = new Intl.NumberFormat("en-US", {
  maximumFractionDigits: 0,
});

function formatCount(value: number): string {
  if (!Number.isFinite(value)) {
    return "0";
  }
  return COUNT_FORMATTER.format(value);
}

const DEFAULT_CAP_UNREPORTED_TOOLTIP =
  "No runner has reported limits.max_active_backlog_items for this repository scope yet.";

const CAP_CONFLICT_TOOLTIP =
  "Live runners reported different max_active_backlog_items values (expected briefly during a config rollout); showing the most recently reported cap.";

const ESCALATED_TOOLTIP = "Escalated issues do not consume CONWIP slots.";

function ConwipGaugeRow({ spec }: { readonly spec: ConwipGaugeRowSpec }) {
  const layout = useMemo(
    () => computeConwipBarLayout(spec.input),
    [spec.input],
  );
  const links = useMemo(() => buildConwipLinks(spec.linkRepo), [spec.linkRepo]);
  const svgAriaLabel = useMemo(
    () => formatConwipAriaLabel(spec.label, layout),
    [spec.label, layout],
  );

  const testId =
    spec.kind === "aggregate"
      ? "conwip-aggregate"
      : `conwip-repo-${spec.label}`;

  return (
    <div
      className={
        spec.kind === "aggregate" ? styles["aggregateRow"] : styles["repoRow"]
      }
      data-testid={testId}
    >
      <div className={styles["rowHeader"]}>
        <div className={styles["rowTitleGroup"]}>
          {spec.kind === "repo" && spec.repo !== null ? (
            <RepoBadge repo={spec.repo} />
          ) : (
            <span className={styles["aggregateTitle"]}>{spec.label}</span>
          )}
        </div>

        <div className={styles["readoutGroup"]}>
          {layout.overCapacity ? (
            <span
              className={styles["overCapBadge"]}
              data-testid="conwip-over-capacity"
            >
              {layout.summaryReadout}
            </span>
          ) : (
            <span
              className={styles["readoutValue"]}
              data-testid="conwip-readout"
            >
              {layout.summaryReadout}
            </span>
          )}

          {layout.utilizationPercentLabel !== null ? (
            <span className={styles["readoutPercent"]}>
              {layout.utilizationPercentLabel}
            </span>
          ) : null}

          {layout.cap === null ? (
            <span
              className={styles["capUnreportedBadge"]}
              title={spec.partialCapNote ?? DEFAULT_CAP_UNREPORTED_TOOLTIP}
              data-testid="conwip-cap-unreported"
            >
              Cap unreported
            </span>
          ) : null}

          {layout.capConflict ? (
            <span
              className={styles["capConflictBadge"]}
              title={CAP_CONFLICT_TOOLTIP}
              data-testid="conwip-cap-conflict"
            >
              Mixed caps
            </span>
          ) : null}
        </div>
      </div>

      <div className={styles["gaugeMain"]}>
        <div className={styles["barColumn"]}>
          <div
            className={cx(
              styles["barFrame"],
              layout.overCapacity && styles["barFrameOverCap"],
            )}
          >
            <svg
              className={styles["svg"]}
              viewBox={`0 0 ${layout.viewBoxWidth} ${layout.viewBoxHeight}`}
              preserveAspectRatio="none"
              role="img"
              aria-label={svgAriaLabel}
            >
              <rect
                x={0}
                y={layout.barY}
                width={layout.viewBoxWidth}
                height={layout.barHeight}
                rx={3}
                ry={3}
                className={
                  layout.overCapacity ? styles["trackOverCap"] : styles["track"]
                }
              />
              {layout.segments.map((segment) => (
                <rect
                  key={segment.kind}
                  x={segment.x}
                  y={layout.barY}
                  width={segment.width}
                  height={layout.barHeight}
                  className={SEGMENT_CLASS_MAP[segment.kind]}
                >
                  <title>{`${segment.label}: ${formatCount(segment.count)}`}</title>
                </rect>
              ))}
              {layout.segments.slice(1).map((segment) => (
                <line
                  key={`divider-${segment.kind}`}
                  x1={segment.x}
                  y1={layout.barY}
                  x2={segment.x}
                  y2={layout.barY + layout.barHeight}
                  className={styles["divider"]}
                />
              ))}
            </svg>
          </div>

          <div className={styles["breakdownRow"]}>
            <Link to={links.inFlightHref} className={styles["metricLink"]}>
              <span
                className={cx(styles["swatch"], styles["segmentInFlight"])}
                aria-hidden="true"
              />
              <span>In Flight</span>
              <span className={styles["metricCount"]}>
                {formatCount(layout.inFlightCount)}
              </span>
            </Link>

            <Link to={links.humanMergeHref} className={styles["metricLink"]}>
              <span
                className={cx(styles["swatch"], styles["segmentHumanMerge"])}
                aria-hidden="true"
              />
              <span>Held by Human Merge</span>
              <span className={styles["metricCount"]}>
                {formatCount(layout.awaitingHumanMergeCount)}
              </span>
            </Link>

            {layout.freeCapacity !== null ? (
              <span className={styles["freeMetric"]}>
                <span
                  className={cx(styles["swatch"], styles["segmentFree"])}
                  aria-hidden="true"
                />
                <span>Free capacity</span>
                <span className={styles["freeCount"]}>
                  {formatCount(layout.freeCapacity)}
                </span>
              </span>
            ) : null}
          </div>
        </div>

        <div className={styles["escalatedColumn"]}>
          <Link
            to={links.escalatedHref}
            className={cx(
              styles["escalatedCard"],
              layout.escalatedCount > 0 && styles["escalatedCardNonZero"],
            )}
            title={ESCALATED_TOOLTIP}
            data-testid="conwip-escalated-link"
          >
            <span className={styles["escalatedTopLine"]}>
              <span className={styles["escalatedLabel"]}>Escalated</span>
              <span className={styles["escalatedCount"]}>
                {formatCount(layout.escalatedCount)}
              </span>
            </span>
            <span className={styles["escalatedHint"]}>Outside CONWIP</span>
          </Link>
        </div>
      </div>
    </div>
  );
}

export function ConwipCapacityBar({
  capacity,
  activeRepo,
}: ConwipCapacityBarProps) {
  const plan = useMemo(
    () => buildConwipDisplayPlan(capacity, activeRepo),
    [capacity, activeRepo],
  );

  if (plan.isEmpty) {
    return (
      <StateNotice
        kind="empty"
        title="No active floor capacity recorded"
        description={
          activeRepo !== null
            ? `No in-flight issues or reporting runners found for ${activeRepo}.`
            : "No in-flight issues or reporting runners found across tracked repositories."
        }
      />
    );
  }

  return (
    <div className={styles["container"]} data-testid="conwip-capacity-bar">
      {plan.aggregate !== null ? (
        <ConwipGaugeRow spec={plan.aggregate} />
      ) : null}

      {plan.repos.length > 0 ? (
        <ul
          className={styles["repoList"]}
          aria-label="Per-repository CONWIP capacity"
        >
          {plan.repos.map((repoSpec) => (
            <li key={repoSpec.id}>
              <ConwipGaugeRow spec={repoSpec} />
            </li>
          ))}
        </ul>
      ) : null}
    </div>
  );
}
