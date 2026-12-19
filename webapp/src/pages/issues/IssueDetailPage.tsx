import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Link, useParams } from "react-router";
import { apiClient } from "../../api/client";
import {
  ISSUE_COMPLETION_EVENTS,
  SSE_EVENT_LIFECYCLE_UPDATED,
  SSE_EVENT_TELEMETRY_EVENT,
} from "../../api/stream";
import type {
  LoopCycle,
  PhaseGanttSelection,
} from "../../charts/phaseGanttGeometry";
import {
  DataTable,
  dataTableClasses,
  ExternalGitHubLink,
  KeyValueList,
  Panel,
  RepoBadge,
  StateNotice,
} from "../../components";
import type { KeyValueItem } from "../../components";
import { cx } from "../../lib/cx";
import {
  formatCompactUtc,
  formatDurationMs,
  formatRelativeTime,
} from "../../lib/format";
import { isPositiveInteger } from "../../lib/githubLinks";
import { buildAgentPath, buildTabHref } from "../../lib/routes";
import { useShell } from "../../shell/ShellContext";
import {
  formatAiCredits,
  formatCompactTokens,
  formatCount,
} from "../agents/agentHelpers";
import { formatStageLabel } from "../fleet/fleetHelpers";
import {
  formatIssueLifecycleStatus,
  formatTimelineDetails,
  formatTimelineSourceLabel,
  highlightedTraceEntries,
  isActiveIssueStatus,
  isAlertTimelineEvent,
  parsePositiveIssueNumber,
  shouldLinkTimelineActor,
  sortTimelineEntriesChronologically,
} from "./issueHelpers";
import type {
  IssueLifecycleStatus,
  IssueTimelineResponse,
  TimelineEntry,
  TimelineEntrySource,
} from "./issueHelpers";
import styles from "./IssueDetailPage.module.css";
import { PhaseTimelineSlot } from "./PhaseTimelineSlot";

type TraceSourceFilter = "all" | TimelineEntrySource;

interface TimelineFetchResult {
  readonly data: IssueTimelineResponse | null;
  readonly notFound: boolean;
  readonly errorMessage: string | null;
}

interface IssueDetailState extends TimelineFetchResult {
  readonly key: string;
}

const TRACE_RELOAD_DEBOUNCE_MS = 250;
const EMPTY_LOOP_CYCLES: readonly LoopCycle[] = [];
const EMPTY_ENTRIES: ReadonlyArray<TimelineEntry> = [];

const STATUS_BADGE_CLASSES: Readonly<
  Record<IssueLifecycleStatus, string | undefined>
> = {
  open: styles["statusOpen"],
  in_progress: styles["statusInProgress"],
  awaiting_review: styles["statusAwaitingReview"],
  awaiting_human_merge: styles["statusAwaitingHumanMerge"],
  merged: styles["statusMerged"],
  closed: styles["statusClosed"],
  escalated: styles["statusEscalated"],
};

async function fetchIssueTimeline(
  repo: string,
  issueNumber: number,
): Promise<TimelineFetchResult> {
  try {
    const result = await apiClient.GET("/v1/issues/{issue_number}/timeline", {
      params: {
        path: { issue_number: issueNumber },
        query: { repo },
      },
    });
    if (result.data !== undefined) {
      return { data: result.data, notFound: false, errorMessage: null };
    }
    if (result.response.status === 404) {
      return { data: null, notFound: true, errorMessage: null };
    }
    return {
      data: null,
      notFound: false,
      errorMessage: `Unable to load issue timeline (HTTP ${result.response.status})`,
    };
  } catch {
    return {
      data: null,
      notFound: false,
      errorMessage: `Unable to reach /v1/issues/${issueNumber}/timeline telemetry endpoint`,
    };
  }
}

function IssueFollowups({
  repo,
  followups,
}: {
  repo: string;
  followups: IssueTimelineResponse["followups"];
}) {
  if (!followups) {
    return <>Unavailable</>;
  }
  const { discovery_outcome, proposed, filed, filing_outcome, issue_numbers } =
    followups;
  const discovery =
    discovery_outcome === "skipped_or_failed"
      ? "Check skipped or failed"
      : discovery_outcome === "measured" && proposed != null
        ? `${formatCount(proposed)} proposed`
        : "Proposals unavailable";
  const filing =
    filing_outcome === "not_attempted" && !filed
      ? "Filing not attempted"
      : filed == null
        ? "Filings unavailable"
        : `${formatCount(filed)} filed`;

  return (
    <>
      {`${discovery} · ${filing}`}
      {filing_outcome === "partial" && " (partial filing)"}
      {filing_outcome === "failed" && " (filing failed)"}
      {issue_numbers?.filter(isPositiveInteger).map((number) => (
        <span key={number}>
          {" "}
          <ExternalGitHubLink target={{ kind: "issue", repo, number }} />
        </span>
      ))}
    </>
  );
}

function StageUsageCell({
  total,
  measured,
  invocations,
  unit,
}: {
  total: number;
  measured: number | undefined;
  invocations: number;
  unit: "credits" | "tokens";
}) {
  if (measured === 0) {
    return <td className={dataTableClasses.numeric}>Unavailable</td>;
  }
  return (
    <td
      className={dataTableClasses.numeric}
      title={unit === "tokens" ? `${formatCount(total)} tokens` : undefined}
    >
      {unit === "credits" ? formatAiCredits(total) : formatCompactTokens(total)}
      {measured !== invocations && (
        <>
          {" "}
          <br />
          <small className={styles["muted"]}>
            {measured === undefined
              ? "(coverage unknown)"
              : `(${formatCount(measured)}/${formatCount(invocations)} measured)`}
          </small>
        </>
      )}
    </td>
  );
}

export function IssueDetailPage() {
  const { issueNumber: rawIssueNumber } = useParams();
  const {
    filters,
    searchParams,
    telemetry,
    subscribeToStream,
    subscribeToRefresh,
  } = useShell();

  const issueNumber = parsePositiveIssueNumber(rawIssueNumber);
  const repo = filters.repo;
  const currentIssueKey =
    issueNumber !== null && repo !== null ? `${repo}#${issueNumber}` : null;

  const [detailState, setDetailState] = useState<IssueDetailState | null>(null);
  const [sourceFilter, setSourceFilter] = useState<TraceSourceFilter>("all");

  const isCurrentLoaded =
    currentIssueKey !== null && detailState?.key === currentIssueKey;
  const timeline = isCurrentLoaded ? detailState.data : null;
  const activeSummary = timeline?.summary ?? null;
  const activeStageBreakdown = timeline?.stage_breakdown ?? [];
  const activeEntries = timeline?.entries ?? EMPTY_ENTRIES;
  const activeNotFound = isCurrentLoaded ? detailState.notFound : false;
  const activeErrorMessage = isCurrentLoaded ? detailState.errorMessage : null;
  const isLoading = currentIssueKey !== null && !isCurrentLoaded;

  const activeRef = useRef<boolean>(true);
  const requestSeqRef = useRef<number>(0);
  const awaitingCompletionRef = useRef(true);

  useEffect(() => {
    // Stage 7 may arrive after the lifecycle already reports a merge.
    awaitingCompletionRef.current =
      activeSummary === null ||
      isActiveIssueStatus(activeSummary.status) ||
      (timeline?.followups?.discovery_outcome === "unknown" &&
        !activeEntries.some((entry) => entry.event === "issue.completed"));
  }, [activeSummary, timeline, activeEntries]);

  const applyTimelineResult = useCallback(
    (
      requestSeq: number,
      targetKey: string,
      result: TimelineFetchResult,
    ): void => {
      if (!activeRef.current || requestSeqRef.current !== requestSeq) {
        return;
      }
      setDetailState((prev) => {
        const retain = result.errorMessage !== null && prev?.key === targetKey;
        return {
          key: targetKey,
          ...result,
          data: retain ? prev.data : result.data,
        };
      });
    },
    [],
  );

  const loadTimeline = useCallback((): Promise<void> => {
    if (issueNumber === null || repo === null || currentIssueKey === null) {
      return Promise.resolve();
    }
    const requestSeq = requestSeqRef.current + 1;
    requestSeqRef.current = requestSeq;
    const targetKey = currentIssueKey;
    return fetchIssueTimeline(repo, issueNumber).then((result) => {
      applyTimelineResult(requestSeq, targetKey, result);
    });
  }, [issueNumber, repo, currentIssueKey, applyTimelineResult]);

  useEffect(() => {
    activeRef.current = true;
    if (currentIssueKey !== null) {
      void loadTimeline();
    }
    return () => {
      activeRef.current = false;
    };
  }, [currentIssueKey, loadTimeline]);

  useEffect(() => {
    if (issueNumber === null || repo === null) {
      return undefined;
    }
    return subscribeToRefresh((reason) => {
      if (reason === "initial" || reason === "scope_change") {
        return;
      }
      if (!awaitingCompletionRef.current) {
        return;
      }
      void loadTimeline();
    });
  }, [issueNumber, repo, subscribeToRefresh, loadTimeline]);

  useEffect(() => {
    if (issueNumber === null || repo === null) {
      return undefined;
    }
    let reloadTimer: ReturnType<typeof setTimeout> | undefined;
    const scheduleReload = () => {
      clearTimeout(reloadTimer);
      reloadTimer = setTimeout(() => {
        void loadTimeline();
      }, TRACE_RELOAD_DEBOUNCE_MS);
    };
    const unsubscribe = subscribeToStream((frame) => {
      if (frame.type === SSE_EVENT_TELEMETRY_EVENT) {
        const { record } = frame.data;
        if (
          record.repo === repo &&
          record.issue_number === issueNumber &&
          ISSUE_COMPLETION_EVENTS.has(record.event)
        ) {
          scheduleReload();
        }
        return;
      }
      if (frame.type !== SSE_EVENT_LIFECYCLE_UPDATED) {
        return;
      }
      const updated = frame.data.lifecycle;
      if (updated.repo !== repo || updated.issue_number !== issueNumber) {
        return;
      }
      setDetailState((prev) => {
        if (prev?.key === currentIssueKey && prev.data !== null) {
          return {
            ...prev,
            data: { ...prev.data, summary: updated },
          };
        }
        return prev;
      });
      if (
        awaitingCompletionRef.current ||
        isActiveIssueStatus(updated.status)
      ) {
        scheduleReload();
      }
    });
    return () => {
      clearTimeout(reloadTimer);
      unsubscribe();
    };
  }, [issueNumber, repo, currentIssueKey, subscribeToStream, loadTimeline]);

  const handleRetry = useCallback(() => {
    setDetailState(null);
    void loadTimeline();
    void telemetry.refresh();
  }, [loadTimeline, telemetry]);

  const sortedEntries = useMemo(
    () => sortTimelineEntriesChronologically(activeEntries),
    [activeEntries],
  );

  // Match by entry identity so a new snapshot never inherits the old rows.
  const [highlighted, setHighlighted] =
    useState<ReadonlySet<TimelineEntry> | null>(null);
  const onSelectionChange = useCallback(
    (selection: PhaseGanttSelection | null) => {
      setHighlighted(
        selection && highlightedTraceEntries(activeEntries, selection),
      );
    },
    [activeEntries],
  );

  const sourceCounts = useMemo(() => {
    let runner = 0;
    let github = 0;
    for (const entry of sortedEntries) {
      if (entry.source === "git_hub") {
        github += 1;
      } else {
        runner += 1;
      }
    }
    return { all: sortedEntries.length, runner, git_hub: github };
  }, [sortedEntries]);

  const filteredEntries = useMemo(() => {
    if (sourceFilter === "all") {
      return sortedEntries;
    }
    return sortedEntries.filter((entry) => entry.source === sourceFilter);
  }, [sortedEntries, sourceFilter]);

  const backHref = buildTabHref("/issues", searchParams);

  if (issueNumber === null) {
    return (
      <div className={styles["page"]}>
        <header className={styles["header"]}>
          <div>
            <h1 className={styles["title"]}>Issue trace</h1>
          </div>
          <Link to={backHref} className={styles["backLink"]}>
            Back to Issues
          </Link>
        </header>
        <StateNotice
          kind="empty"
          title="Invalid issue number"
          description="Select a tracked issue from the Issues index to inspect its lifecycle trace."
        />
      </div>
    );
  }

  if (repo === null) {
    return (
      <div className={styles["page"]}>
        <header className={styles["header"]}>
          <div>
            <h1 className={styles["title"]}>{`Issue #${issueNumber}`}</h1>
            <p className={styles["description"]}>
              Issue numbers are repository-scoped. Specify{" "}
              <span className={styles["monoInline"]}>
                ?repo=&lt;owner/name&gt;
              </span>{" "}
              or select a repository above.
            </p>
          </div>
          <Link to={backHref} className={styles["backLink"]}>
            Back to Issues
          </Link>
        </header>
        <StateNotice
          kind="empty"
          title="Repository required"
          description="Choose a repository from the Repository filter or open this issue from the Issues index so the telemetry API can resolve its trace."
        />
      </div>
    );
  }

  const headerMetadataItems: KeyValueItem[] =
    activeSummary !== null
      ? (() => {
          const items: KeyValueItem[] = [
            {
              label: "Trace ID",
              value: activeSummary.issue_trace_id,
              mono: true,
            },
            {
              label: "Owner",
              value:
                activeSummary.owner_agent !== undefined &&
                activeSummary.owner_agent !== null &&
                activeSummary.owner_agent.length > 0 ? (
                  <Link
                    to={buildAgentPath(activeSummary.owner_agent, searchParams)}
                    className={styles["agentLink"]}
                  >
                    {activeSummary.owner_agent}
                  </Link>
                ) : (
                  <span className={styles["muted"]}>Unassigned</span>
                ),
            },
            {
              label: "Pull Request",
              value:
                activeSummary.pr_number !== undefined &&
                activeSummary.pr_number !== null &&
                isPositiveInteger(activeSummary.pr_number) ? (
                  <ExternalGitHubLink
                    target={{
                      kind: "pr",
                      repo,
                      number: activeSummary.pr_number,
                    }}
                  >
                    {`#${activeSummary.pr_number}`}
                  </ExternalGitHubLink>
                ) : (
                  <span className={styles["muted"]}>None</span>
                ),
            },
            {
              label: "Updated",
              value: (
                <time
                  dateTime={activeSummary.updated_at}
                  title={formatCompactUtc(activeSummary.updated_at)}
                >
                  {`${formatRelativeTime(activeSummary.updated_at)} (${formatCompactUtc(activeSummary.updated_at)})`}
                </time>
              ),
              mono: true,
            },
          ];

          if (
            activeSummary.issue_created_at !== undefined &&
            activeSummary.issue_created_at !== null
          ) {
            items.push({
              label: "Created",
              value: formatCompactUtc(activeSummary.issue_created_at),
              mono: true,
            });
          }

          if (
            activeSummary.first_claimed_at !== undefined &&
            activeSummary.first_claimed_at !== null
          ) {
            items.push({
              label: "First Claimed",
              value: formatCompactUtc(activeSummary.first_claimed_at),
              mono: true,
            });
          }

          if (
            activeSummary.merged_at !== undefined &&
            activeSummary.merged_at !== null
          ) {
            const mergedBy = activeSummary.merged_by?.trim() ?? "";
            items.push({
              label: "Merged",
              value:
                mergedBy.length > 0
                  ? `${formatCompactUtc(activeSummary.merged_at)} by ${mergedBy}`
                  : formatCompactUtc(activeSummary.merged_at),
              mono: true,
            });
          } else if (
            activeSummary.closed_at !== undefined &&
            activeSummary.closed_at !== null
          ) {
            items.push({
              label: "Closed",
              value: formatCompactUtc(activeSummary.closed_at),
              mono: true,
            });
          }

          items.push({
            label: "Stage 7 follow-ups",
            value: isActiveIssueStatus(activeSummary.status) ? (
              "Awaiting completion"
            ) : (
              <IssueFollowups repo={repo} followups={timeline?.followups} />
            ),
            mono: true,
          });
          return items;
        })()
      : [];

  return (
    <div className={styles["page"]}>
      <header className={styles["header"]}>
        <div>
          <div className={styles["titleRow"]}>
            <h1 className={styles["title"]}>{`Issue #${issueNumber}`}</h1>
            <RepoBadge repo={repo} />
            {activeSummary !== null ? (
              <span
                className={cx(
                  styles["statusBadge"],
                  STATUS_BADGE_CLASSES[activeSummary.status],
                )}
              >
                {formatIssueLifecycleStatus(activeSummary.status)}
              </span>
            ) : null}
          </div>
          <div className={styles["description"]}>
            <ExternalGitHubLink
              target={{
                kind: "issue",
                repo,
                number: issueNumber,
              }}
            >
              {`${repo}#${issueNumber}`}
            </ExternalGitHubLink>
            {activeSummary !== null &&
            isActiveIssueStatus(activeSummary.status) ? (
              <>
                <span>·</span>
                <span className={styles["liveHint"]}>
                  Live lifecycle updates enabled
                </span>
              </>
            ) : null}
          </div>
        </div>
        <Link to={backHref} className={styles["backLink"]}>
          Back to Issues
        </Link>
      </header>

      {isLoading && activeSummary === null ? (
        <StateNotice
          kind="loading"
          title="Loading issue trace"
          description={`Fetching unified timeline for ${repo}#${issueNumber}.`}
        />
      ) : activeNotFound && activeSummary === null ? (
        <StateNotice
          kind="empty"
          title="Issue trace not found"
          description={`No telemetry trace was recorded for ${repo}#${issueNumber}.`}
        />
      ) : activeErrorMessage !== null && activeSummary === null ? (
        <StateNotice
          kind="error"
          title="Unable to load issue trace"
          description={activeErrorMessage}
          onRetry={handleRetry}
        />
      ) : activeSummary !== null && timeline !== null ? (
        <>
          {activeErrorMessage !== null ? (
            <StateNotice
              kind="error"
              title="Timeline refresh failed"
              description={activeErrorMessage}
              onRetry={handleRetry}
            />
          ) : null}

          <Panel
            title="Issue Summary"
            subtitle="Deterministic trace identity, ownership, linked pull request, and lifecycle milestones"
          >
            <KeyValueList items={headerMetadataItems} />
          </Panel>

          <section
            className={styles["metricsGrid"]}
            aria-label="Issue lifecycle metrics"
          >
            <div className={styles["metricCard"]}>
              <span className={styles["metricLabel"]}>Lead Time</span>
              <span className={styles["metricValue"]}>
                {formatDurationMs(activeSummary.lead_time_ms)}
              </span>
            </div>
            <div className={styles["metricCard"]}>
              <span className={styles["metricLabel"]}>Cycle Time</span>
              <span className={styles["metricValue"]}>
                {formatDurationMs(activeSummary.cycle_time_ms)}
              </span>
            </div>
            <div className={styles["metricCard"]}>
              <span className={styles["metricLabel"]}>Active Execution</span>
              <span className={styles["metricValue"]}>
                {formatDurationMs(activeSummary.active_agent_execution_ms)}
              </span>
            </div>
            <div className={styles["metricCard"]}>
              <span className={styles["metricLabel"]}>Rework</span>
              <span className={styles["metricValue"]}>
                {`${formatCount(activeSummary.rework_rounds)} ${activeSummary.rework_rounds === 1 ? "round" : "rounds"}`}
              </span>
              <span className={styles["metricSubtext"]}>
                {`${formatDurationMs(activeSummary.rework_ms)} · ${formatCount(activeSummary.review_rounds)} ${activeSummary.review_rounds === 1 ? "review" : "reviews"} · ${formatCount(activeSummary.escalation_count)} esc`}
              </span>
            </div>
            <div className={styles["metricCard"]}>
              <span className={styles["metricLabel"]}>AI Spend</span>
              <span className={styles["metricValue"]}>
                {`${formatAiCredits(activeSummary.total_ai_credits)} cr`}
              </span>
              <span
                className={styles["metricSubtext"]}
                title={`${formatCount(activeSummary.total_input_tokens)} input / ${formatCount(activeSummary.total_output_tokens)} output tokens`}
              >
                {`${formatCompactTokens(activeSummary.total_input_tokens)} in / ${formatCompactTokens(activeSummary.total_output_tokens)} out`}
              </span>
            </div>
          </section>

          <PhaseTimelineSlot
            key={JSON.stringify([currentIssueKey, filters])}
            phaseSpans={timeline.phase_spans}
            loopCycles={timeline.loop_cycles ?? EMPTY_LOOP_CYCLES}
            postEscalationRequeueMs={timeline.post_escalation_requeue_ms}
            entries={sortedEntries}
            summary={activeSummary}
            onActiveSelectionChange={onSelectionChange}
          />

          <Panel
            title="Stage Breakdown"
            subtitle="Invocations, duration, AI credits, and tokens by stage and model settings"
            actions={
              <span className={styles["countBadge"]}>
                {`${activeStageBreakdown.length} ${activeStageBreakdown.length === 1 ? "group" : "groups"}`}
              </span>
            }
            flush
          >
            {activeStageBreakdown.length === 0 ? (
              <div className={styles["emptyWrap"]}>
                <StateNotice
                  kind="empty"
                  title="No stage breakdown recorded"
                  description="Per-stage invocation metrics will appear after runner stages complete."
                />
              </div>
            ) : (
              <DataTable caption="Per-stage execution breakdown">
                <thead>
                  <tr>
                    <th scope="col">Stage</th>
                    <th scope="col">Model</th>
                    <th scope="col">Reasoning Effort</th>
                    <th scope="col">Context Tier</th>
                    <th scope="col" className={dataTableClasses.numeric}>
                      Invocations
                    </th>
                    <th scope="col" className={dataTableClasses.numeric}>
                      Total Duration
                    </th>
                    <th scope="col" className={dataTableClasses.numeric}>
                      AI Credits
                    </th>
                    <th scope="col" className={dataTableClasses.numeric}>
                      Input Tokens
                    </th>
                    <th scope="col" className={dataTableClasses.numeric}>
                      Output Tokens
                    </th>
                  </tr>
                </thead>
                <tbody>
                  {activeStageBreakdown.map((item) => (
                    <tr
                      key={JSON.stringify([
                        item.stage,
                        item.model,
                        item.reasoning_effort,
                        item.context_tier,
                      ])}
                    >
                      <td className={styles["stageNameCell"]}>
                        {formatStageLabel(item.stage)}
                      </td>
                      <td className={styles["monoCell"]}>
                        {item.model ?? (
                          <span className={styles["muted"]}>—</span>
                        )}
                      </td>
                      <td className={styles["monoCell"]}>
                        {item.reasoning_effort ?? (
                          <span className={styles["muted"]}>—</span>
                        )}
                      </td>
                      <td className={styles["monoCell"]}>
                        {item.context_tier ?? (
                          <span className={styles["muted"]}>—</span>
                        )}
                      </td>
                      <td className={dataTableClasses.numeric}>
                        {formatCount(item.invocations)}
                      </td>
                      <td className={dataTableClasses.numeric}>
                        {formatDurationMs(item.total_duration_ms)}
                      </td>
                      <StageUsageCell
                        unit="credits"
                        total={item.total_ai_credits}
                        measured={item.measured_ai_credits}
                        invocations={item.invocations}
                      />
                      <StageUsageCell
                        unit="tokens"
                        total={item.total_input_tokens}
                        measured={item.measured_input_tokens}
                        invocations={item.invocations}
                      />
                      <StageUsageCell
                        unit="tokens"
                        total={item.total_output_tokens}
                        measured={item.measured_output_tokens}
                        invocations={item.invocations}
                      />
                    </tr>
                  ))}
                </tbody>
              </DataTable>
            )}
          </Panel>

          <Panel
            title="Unified Event Trace"
            subtitle="Chronological runner stages, checks, retries, escalations, and reconciled GitHub milestones"
            actions={
              <fieldset
                className={styles["sourceFilters"]}
                aria-label="Filter trace by source"
              >
                {(
                  [
                    { id: "all", label: `All (${sourceCounts.all})` },
                    { id: "runner", label: `Runner (${sourceCounts.runner})` },
                    {
                      id: "git_hub",
                      label: `GitHub (${sourceCounts.git_hub})`,
                    },
                  ] as const
                ).map((option) => (
                  <button
                    key={option.id}
                    type="button"
                    aria-pressed={sourceFilter === option.id}
                    className={cx(
                      styles["sourceFilterButton"],
                      sourceFilter === option.id &&
                        styles["sourceFilterButtonActive"],
                    )}
                    onClick={() => setSourceFilter(option.id)}
                  >
                    {option.label}
                  </button>
                ))}
              </fieldset>
            }
            flush
          >
            {filteredEntries.length === 0 ? (
              <div className={styles["emptyWrap"]}>
                <StateNotice
                  kind="empty"
                  title="No timeline entries recorded"
                  description={
                    sourceFilter === "all"
                      ? "No runner or GitHub milestone events have been recorded for this issue yet."
                      : `No ${formatTimelineSourceLabel(sourceFilter)} entries match the active source filter.`
                  }
                />
              </div>
            ) : (
              <ol className={styles["traceList"]}>
                {filteredEntries.map((entry, idx) => {
                  const detailPairs = formatTimelineDetails(entry.details);
                  const actor = entry.agent_or_actor?.trim() ?? "";
                  const hasPr =
                    entry.pr_number !== undefined &&
                    entry.pr_number !== null &&
                    isPositiveInteger(entry.pr_number);
                  const isAlert = isAlertTimelineEvent(entry.event);
                  const matchesSelection = highlighted?.has(entry);

                  return (
                    <li
                      key={`${entry.ts}-${entry.source}-${entry.event}-${idx}`}
                      className={cx(
                        styles["traceRow"],
                        matchesSelection && styles["traceMatch"],
                      )}
                    >
                      <div className={styles["tracePrimary"]}>
                        {matchesSelection && (
                          <span className={styles["matchLabel"]}>
                            Timeline match
                          </span>
                        )}
                        <time
                          dateTime={entry.ts}
                          title={formatCompactUtc(entry.ts)}
                          className={styles["traceTimestamp"]}
                        >
                          {formatCompactUtc(entry.ts)}
                        </time>
                        <span
                          className={cx(
                            styles["sourceBadge"],
                            entry.source === "git_hub"
                              ? styles["sourceGitHub"]
                              : styles["sourceRunner"],
                          )}
                        >
                          {formatTimelineSourceLabel(entry.source)}
                        </span>
                        <span
                          className={cx(
                            styles["eventName"],
                            isAlert && styles["eventNameAlert"],
                          )}
                        >
                          {entry.event}
                        </span>
                        {entry.stage !== undefined && entry.stage !== null ? (
                          <span className={styles["stageChip"]}>
                            {formatStageLabel(entry.stage)}
                          </span>
                        ) : null}
                        {entry.workflow !== undefined &&
                        entry.workflow !== null ? (
                          <span className={styles["workflowChip"]}>
                            {entry.workflow}
                          </span>
                        ) : null}
                        {actor.length > 0 ? (
                          shouldLinkTimelineActor(entry) ? (
                            <Link
                              to={buildAgentPath(actor, searchParams)}
                              className={styles["agentLink"]}
                            >
                              {actor}
                            </Link>
                          ) : (
                            <span className={styles["actorText"]}>{actor}</span>
                          )
                        ) : null}
                        {hasPr ? (
                          <ExternalGitHubLink
                            target={{
                              kind: "pr",
                              repo,
                              number: entry.pr_number!,
                            }}
                          >
                            {`PR #${entry.pr_number!}`}
                          </ExternalGitHubLink>
                        ) : null}
                      </div>

                      {detailPairs.length > 0 ? (
                        <dl className={styles["detailList"]}>
                          {detailPairs.map((pair) => (
                            <div
                              key={pair.key}
                              className={styles["detailItem"]}
                            >
                              <dt className={styles["detailKey"]}>
                                {pair.key}
                              </dt>
                              <dd className={styles["detailValue"]}>
                                {pair.value}
                              </dd>
                            </div>
                          ))}
                        </dl>
                      ) : null}
                    </li>
                  );
                })}
              </ol>
            )}
          </Panel>
        </>
      ) : null}
    </div>
  );
}
