import { useMemo, useState } from "react";
import { Link } from "react-router";
import type { TelemetryStreamEvent } from "../../api/stream";
import {
  ExternalGitHubLink,
  Panel,
  RepoBadge,
  StateNotice,
} from "../../components";
import { cx } from "../../lib/cx";
import { formatCompactUtc } from "../../lib/format";
import { isPositiveInteger } from "../../lib/githubLinks";
import { buildAgentPath, buildIssuePath } from "../../lib/routes";
import {
  filterLiveTailEvents,
  formatStageLabel,
  INITIAL_LIVE_TAIL_FILTERS,
  LOG_LEVEL_OPTIONS,
  MAX_LIVE_TAIL_EVENTS,
  reconcileLiveTailFilters,
} from "./fleetHelpers";
import type {
  FleetScopeFilter,
  LiveTailFilterState,
  LogLevel,
} from "./fleetHelpers";
import styles from "./LiveEventTail.module.css";

export interface LiveEventTailProps {
  readonly events: ReadonlyArray<TelemetryStreamEvent>;
  readonly scope: FleetScopeFilter;
  readonly showRepoBadge: boolean;
  readonly searchParams: URLSearchParams;
  readonly onSelectRepo: (repo: string) => void;
  readonly onClearEvents?: () => void;
}

const LEVEL_CLASS_NAMES: Readonly<Record<LogLevel, string | undefined>> = {
  debug: styles["levelDebug"],
  info: styles["levelInfo"],
  warn: styles["levelWarn"],
  error: styles["levelError"],
};

function levelClassName(level: LogLevel): string | undefined {
  return LEVEL_CLASS_NAMES[level];
}

export function LiveEventTail({
  events,
  scope,
  showRepoBadge,
  searchParams,
  onSelectRepo,
  onClearEvents,
}: LiveEventTailProps) {
  const [isExpanded, setIsExpanded] = useState<boolean>(true);
  const [tailFilters, setTailFilters] = useState<LiveTailFilterState>(
    INITIAL_LIVE_TAIL_FILTERS,
  );
  const [trackedScope, setTrackedScope] = useState<FleetScopeFilter>(scope);

  if (trackedScope.repo !== scope.repo || trackedScope.agent !== scope.agent) {
    setTrackedScope(scope);
    const reconciled = reconcileLiveTailFilters(tailFilters, scope, events);
    if (reconciled !== tailFilters) {
      setTailFilters(reconciled);
    }
  }

  const repoOptions = useMemo(() => {
    const set = new Set<string>();
    for (const entry of events) {
      if (entry.record.repo.length > 0) {
        set.add(entry.record.repo);
      }
    }
    if (tailFilters.repo.length > 0) {
      set.add(tailFilters.repo);
    }
    return Array.from(set).sort((a, b) => a.localeCompare(b));
  }, [events, tailFilters.repo]);

  const agentOptions = useMemo(() => {
    const set = new Set<string>();
    for (const entry of events) {
      if (entry.record.agent.length > 0) {
        set.add(entry.record.agent);
      }
    }
    if (tailFilters.agent.length > 0) {
      set.add(tailFilters.agent);
    }
    return Array.from(set).sort((a, b) => a.localeCompare(b));
  }, [events, tailFilters.agent]);

  const stageOptions = useMemo(() => {
    const set = new Set<string>();
    for (const entry of events) {
      const stage = entry.record.stage;
      if (stage !== undefined && stage !== null && stage.length > 0) {
        set.add(stage);
      }
    }
    if (tailFilters.stage.length > 0) {
      set.add(tailFilters.stage);
    }
    return Array.from(set).sort((a, b) => a.localeCompare(b));
  }, [events, tailFilters.stage]);

  const filteredEvents = useMemo(
    () => filterLiveTailEvents(events, tailFilters),
    [events, tailFilters],
  );

  const hasActiveFilters =
    tailFilters.repo.length > 0 ||
    tailFilters.agent.length > 0 ||
    tailFilters.stage.length > 0 ||
    tailFilters.level.length > 0;

  const panelActions = (
    <div className={styles["headerActions"]}>
      <span className={styles["countBadge"]} data-testid="live-tail-count">
        {`${filteredEvents.length} / ${events.length} (max ${MAX_LIVE_TAIL_EVENTS})`}
      </span>
      {onClearEvents !== undefined && events.length > 0 ? (
        <button
          type="button"
          className={styles["secondaryButton"]}
          onClick={onClearEvents}
        >
          Clear
        </button>
      ) : null}
      <button
        type="button"
        className={styles["toggleButton"]}
        aria-expanded={isExpanded}
        aria-controls="live-event-tail-body"
        onClick={() => setIsExpanded((prev) => !prev)}
      >
        {isExpanded ? "Collapse" : "Expand"}
      </button>
    </div>
  );

  return (
    <Panel
      title="Live Event Tail"
      subtitle={`Latest ${MAX_LIVE_TAIL_EVENTS} telemetry events streamed in memory`}
      actions={panelActions}
      flush
    >
      {isExpanded ? (
        <div id="live-event-tail-body" className={styles["body"]}>
          <fieldset
            className={styles["filters"]}
            aria-label="Live event filters"
          >
            <label className={styles["filterField"]}>
              <span className={styles["filterLabel"]}>Event repo</span>
              <select
                aria-label="Event repo"
                className={styles["select"]}
                value={tailFilters.repo}
                onChange={(event) =>
                  setTailFilters((prev) => ({
                    ...prev,
                    repo: event.target.value,
                  }))
                }
              >
                <option value="">All repositories</option>
                {repoOptions.map((repo) => (
                  <option key={repo} value={repo}>
                    {repo}
                  </option>
                ))}
              </select>
            </label>

            <label className={styles["filterField"]}>
              <span className={styles["filterLabel"]}>Event agent</span>
              <select
                aria-label="Event agent"
                className={styles["select"]}
                value={tailFilters.agent}
                onChange={(event) =>
                  setTailFilters((prev) => ({
                    ...prev,
                    agent: event.target.value,
                  }))
                }
              >
                <option value="">All agents</option>
                {agentOptions.map((agent) => (
                  <option key={agent} value={agent}>
                    {agent}
                  </option>
                ))}
              </select>
            </label>

            <label className={styles["filterField"]}>
              <span className={styles["filterLabel"]}>Event stage</span>
              <select
                aria-label="Event stage"
                className={styles["select"]}
                value={tailFilters.stage}
                onChange={(event) =>
                  setTailFilters((prev) => ({
                    ...prev,
                    stage: event.target.value,
                  }))
                }
              >
                <option value="">All stages</option>
                {stageOptions.map((stage) => (
                  <option key={stage} value={stage}>
                    {formatStageLabel(stage)}
                  </option>
                ))}
              </select>
            </label>

            <label className={styles["filterField"]}>
              <span className={styles["filterLabel"]}>Event level</span>
              <select
                aria-label="Event level"
                className={styles["select"]}
                value={tailFilters.level}
                onChange={(event) =>
                  setTailFilters((prev) => ({
                    ...prev,
                    level: event.target.value,
                  }))
                }
              >
                <option value="">All levels</option>
                {LOG_LEVEL_OPTIONS.map((level) => (
                  <option key={level} value={level}>
                    {level}
                  </option>
                ))}
              </select>
            </label>

            {hasActiveFilters ? (
              <button
                type="button"
                className={styles["secondaryButton"]}
                onClick={() => setTailFilters(INITIAL_LIVE_TAIL_FILTERS)}
              >
                Reset filters
              </button>
            ) : null}
          </fieldset>

          {filteredEvents.length === 0 ? (
            <div className={styles["emptyWrap"]}>
              <StateNotice
                kind="empty"
                title={
                  events.length === 0
                    ? "Waiting for live telemetry events"
                    : "No events match the active filters"
                }
                description={
                  events.length === 0
                    ? "Stage transitions, check results, and runner events will appear here as they stream in."
                    : "Adjust or reset the repository, agent, stage, or level filters above."
                }
              />
            </div>
          ) : (
            <ol
              className={styles["eventList"]}
              aria-label="Live telemetry events"
            >
              {filteredEvents.map((entry) => {
                const { record } = entry;
                const issueNumber =
                  record.issue_number !== undefined &&
                  record.issue_number !== null &&
                  isPositiveInteger(record.issue_number)
                    ? record.issue_number
                    : null;
                const prNumber =
                  record.pr_number !== undefined &&
                  record.pr_number !== null &&
                  isPositiveInteger(record.pr_number)
                    ? record.pr_number
                    : null;

                return (
                  <li
                    key={`${entry.seq}-${record.event_id}`}
                    className={styles["eventRow"]}
                  >
                    <time
                      dateTime={record.ts}
                      className={styles["timestamp"]}
                      title={record.ts}
                    >
                      {formatCompactUtc(record.ts)}
                    </time>

                    <span
                      className={cx(
                        styles["levelBadge"],
                        levelClassName(record.level),
                      )}
                    >
                      {record.level}
                    </span>

                    {showRepoBadge ? (
                      <RepoBadge repo={record.repo} onSelect={onSelectRepo} />
                    ) : null}

                    <Link
                      to={buildAgentPath(record.agent, searchParams)}
                      className={styles["agentLink"]}
                    >
                      {record.agent}
                    </Link>

                    {record.stage !== undefined && record.stage !== null ? (
                      <span className={styles["stageTag"]}>
                        {formatStageLabel(record.stage)}
                      </span>
                    ) : null}

                    <span className={styles["eventName"]}>{record.event}</span>

                    {issueNumber !== null ? (
                      <Link
                        to={buildIssuePath(issueNumber, record.repo)}
                        className={styles["issueLink"]}
                      >
                        {`#${issueNumber}`}
                      </Link>
                    ) : null}

                    {prNumber !== null ? (
                      <ExternalGitHubLink
                        target={{
                          kind: "pr",
                          repo: record.repo,
                          number: prNumber,
                        }}
                      />
                    ) : null}
                  </li>
                );
              })}
            </ol>
          )}
        </div>
      ) : null}
    </Panel>
  );
}
