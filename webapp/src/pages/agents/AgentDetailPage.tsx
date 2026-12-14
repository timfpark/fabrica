import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Link, useParams } from "react-router";
import { apiClient } from "../../api/client";
import {
  SSE_EVENT_FLEET_UPDATED,
  SSE_EVENT_TELEMETRY_EVENT,
} from "../../api/stream";
import {
  DataTable,
  dataTableClasses,
  ExternalGitHubLink,
  Panel,
  RepoBadge,
  StateNotice,
  StatusPill,
} from "../../components";
import { cx } from "../../lib/cx";
import type { TimeBounds } from "../../lib/filters";
import {
  formatCompactUtc,
  formatElapsedDuration,
  formatRelativeTime,
} from "../../lib/format";
import { isPositiveInteger } from "../../lib/githubLinks";
import { buildIssuePath, buildTabHref } from "../../lib/routes";
import { useShell } from "../../shell/ShellContext";
import {
  formatStageLabel,
  matchesFleetScope,
  sortFleetAgents,
  upsertFleetAgent,
} from "../fleet/fleetHelpers";
import {
  appendPaginatedAgentEvents,
  DEFAULT_AGENT_EVENT_LIMIT,
  formatAiCredits,
  formatCompactTokens,
  formatCount,
  formatIssueLifecycleStatus,
  prependLiveAgentEvent,
  resolveParticipationRole,
  rollupFleetStatus,
} from "./agentHelpers";
import type {
  AgentActivityResponse,
  AgentActivityTotals,
  AgentIssueWorkItem,
  AgentParticipationRole,
  AgentRepoActivitySummary,
  FleetAgentStatus,
  FleetAgentView,
  LogLevel,
  StoredTelemetryEvent,
} from "./agentHelpers";
import styles from "./AgentDetailPage.module.css";
import { AgentLiveStatusStrip } from "./AgentLiveStatusStrip";

interface AgentActivityFetchResult {
  readonly data: AgentActivityResponse | null;
  readonly errorMessage: string | null;
}

interface AgentDetailState {
  readonly key: string;
  readonly snapshotSeq: number;
  readonly snapshotOverallStatus: FleetAgentStatus;
  readonly fleetStates: ReadonlyArray<FleetAgentView>;
  readonly totals: AgentActivityTotals | null;
  readonly repos: ReadonlyArray<AgentRepoActivitySummary>;
  readonly recentIssues: ReadonlyArray<AgentIssueWorkItem>;
  readonly events: ReadonlyArray<StoredTelemetryEvent>;
  readonly nextCursor: string | null;
  readonly snapshotBounds: TimeBounds | null;
  readonly isLoadingMore: boolean;
  readonly errorMessage: string | null;
  readonly loadMoreError: string | null;
}

const EMPTY_FLEET_STATES: ReadonlyArray<FleetAgentView> = [];
const EMPTY_REPOS: ReadonlyArray<AgentRepoActivitySummary> = [];
const EMPTY_RECENT_ISSUES: ReadonlyArray<AgentIssueWorkItem> = [];
const EMPTY_EVENTS: ReadonlyArray<StoredTelemetryEvent> = [];

const LEVEL_CLASS_NAMES: Readonly<Record<LogLevel, string | undefined>> = {
  debug: styles["levelDebug"],
  info: styles["levelInfo"],
  warn: styles["levelWarn"],
  error: styles["levelError"],
};

const ROLE_CLASS_NAMES: Readonly<
  Record<AgentParticipationRole, string | undefined>
> = {
  author: styles["roleAuthor"],
  reviewer: styles["roleReviewer"],
  both: styles["roleBoth"],
};

async function fetchAgentActivity(
  agent: string,
  repo: string | null,
  from: string,
  to: string,
  cursor: string | null = null,
): Promise<AgentActivityFetchResult> {
  const query: {
    repo?: string;
    from?: string;
    to?: string;
    limit?: number;
    cursor?: string;
  } = {
    from,
    to,
    limit: DEFAULT_AGENT_EVENT_LIMIT,
  };
  if (repo !== null) {
    query.repo = repo;
  }
  if (cursor !== null && cursor.length > 0) {
    query.cursor = cursor;
  }

  try {
    const result = await apiClient.GET("/v1/agents/{agent}/activity", {
      params: {
        path: { agent },
        query,
      },
    });
    if (result.data !== undefined) {
      return { data: result.data, errorMessage: null };
    }
    return {
      data: null,
      errorMessage: `Unable to load activity for ${agent} (HTTP ${result.response.status})`,
    };
  } catch {
    return {
      data: null,
      errorMessage: `Unable to reach /v1/agents/${encodeURIComponent(agent)}/activity endpoint`,
    };
  }
}

export function AgentDetailPage() {
  const { agent: rawAgent = "" } = useParams();
  const agent = rawAgent.trim();

  const {
    filters,
    searchParams,
    setRepo,
    getTimeBounds,
    telemetry,
    subscribeToStream,
    subscribeToRefresh,
  } = useShell();

  const currentScopeKey = useMemo(
    () =>
      agent.length > 0
        ? JSON.stringify([
            agent,
            filters.repo,
            filters.window,
            filters.from,
            filters.to,
          ])
        : null,
    [agent, filters.repo, filters.window, filters.from, filters.to],
  );

  const [detailState, setDetailState] = useState<AgentDetailState | null>(null);

  const isCurrentLoaded =
    currentScopeKey !== null && detailState?.key === currentScopeKey;
  const activeSnapshotSeq = isCurrentLoaded ? detailState.snapshotSeq : 0;
  const activeSnapshotOverallStatus: FleetAgentStatus = isCurrentLoaded
    ? detailState.snapshotOverallStatus
    : "offline";
  const activeFleetStates = isCurrentLoaded
    ? detailState.fleetStates
    : EMPTY_FLEET_STATES;
  const activeTotals = isCurrentLoaded ? detailState.totals : null;
  const activeRepos = isCurrentLoaded ? detailState.repos : EMPTY_REPOS;
  const activeRecentIssues = isCurrentLoaded
    ? detailState.recentIssues
    : EMPTY_RECENT_ISSUES;
  const activeEvents = isCurrentLoaded ? detailState.events : EMPTY_EVENTS;
  const activeNextCursor = isCurrentLoaded ? detailState.nextCursor : null;
  const activeSnapshotBounds = isCurrentLoaded
    ? detailState.snapshotBounds
    : null;
  const activeIsLoadingMore = isCurrentLoaded
    ? detailState.isLoadingMore
    : false;
  const activeErrorMessage = isCurrentLoaded ? detailState.errorMessage : null;
  const activeLoadMoreError = isCurrentLoaded
    ? detailState.loadMoreError
    : null;
  const isLoading = currentScopeKey !== null && !isCurrentLoaded;

  const overallStatus = useMemo(
    () => rollupFleetStatus(activeFleetStates, activeSnapshotOverallStatus),
    [activeFleetStates, activeSnapshotOverallStatus],
  );

  const activeRef = useRef<boolean>(true);
  const currentScopeKeyRef = useRef<string | null>(currentScopeKey);
  const requestSeqRef = useRef<number>(0);
  const appliedSnapshotSeqRef = useRef<number>(0);
  const loadMoreSeqRef = useRef<number>(0);

  const applySnapshot = useCallback(
    (
      requestSeq: number,
      targetKey: string,
      bounds: TimeBounds,
      result: AgentActivityFetchResult,
    ): void => {
      if (!activeRef.current || requestSeqRef.current !== requestSeq) {
        return;
      }
      const { data, errorMessage } = result;
      let nextSnapshotSeq: number | null = null;
      if (data !== null) {
        appliedSnapshotSeqRef.current += 1;
        nextSnapshotSeq = appliedSnapshotSeqRef.current;
      }
      setDetailState((prev) => {
        if (data !== null && nextSnapshotSeq !== null) {
          return {
            key: targetKey,
            snapshotSeq: nextSnapshotSeq,
            snapshotOverallStatus: data.overall_status,
            fleetStates: data.fleet_states,
            totals: data.totals,
            repos: data.repos,
            recentIssues: data.recent_issues,
            events: data.recent_events,
            nextCursor: data.next_cursor ?? null,
            snapshotBounds: bounds,
            isLoadingMore: false,
            errorMessage: null,
            loadMoreError: null,
          };
        }
        const isSameKey = prev !== null && prev.key === targetKey;
        return {
          key: targetKey,
          snapshotSeq: isSameKey ? prev.snapshotSeq : 0,
          snapshotOverallStatus: isSameKey
            ? prev.snapshotOverallStatus
            : "offline",
          fleetStates: isSameKey ? prev.fleetStates : EMPTY_FLEET_STATES,
          totals: isSameKey ? prev.totals : null,
          repos: isSameKey ? prev.repos : EMPTY_REPOS,
          recentIssues: isSameKey ? prev.recentIssues : EMPTY_RECENT_ISSUES,
          events: isSameKey ? prev.events : EMPTY_EVENTS,
          nextCursor: isSameKey ? prev.nextCursor : null,
          snapshotBounds: isSameKey ? prev.snapshotBounds : null,
          isLoadingMore: isSameKey ? prev.isLoadingMore : false,
          errorMessage,
          loadMoreError: isSameKey ? prev.loadMoreError : null,
        };
      });
    },
    [],
  );

  const loadActivity = useCallback((): Promise<void> => {
    if (agent.length === 0 || currentScopeKey === null) {
      return Promise.resolve();
    }
    const requestSeq = requestSeqRef.current + 1;
    requestSeqRef.current = requestSeq;
    const targetKey = currentScopeKey;
    const bounds = getTimeBounds();
    return fetchAgentActivity(agent, filters.repo, bounds.from, bounds.to).then(
      (result) => {
        applySnapshot(requestSeq, targetKey, bounds, result);
      },
    );
  }, [agent, currentScopeKey, filters.repo, getTimeBounds, applySnapshot]);

  useEffect(() => {
    activeRef.current = true;
    currentScopeKeyRef.current = currentScopeKey;
    if (currentScopeKey !== null) {
      void loadActivity();
    }
    return () => {
      activeRef.current = false;
      requestSeqRef.current += 1;
      appliedSnapshotSeqRef.current += 1;
    };
  }, [currentScopeKey, loadActivity]);

  useEffect(() => {
    if (currentScopeKey === null) {
      return undefined;
    }
    return subscribeToRefresh((reason) => {
      if (reason === "initial" || reason === "scope_change") {
        return;
      }
      void loadActivity();
    });
  }, [currentScopeKey, subscribeToRefresh, loadActivity]);

  useEffect(() => {
    if (agent.length === 0 || currentScopeKey === null) {
      return undefined;
    }
    const scope = { repo: filters.repo, agent };
    const targetKey = currentScopeKey;
    return subscribeToStream((frame) => {
      if (frame.type === SSE_EVENT_FLEET_UPDATED) {
        const updated = frame.data.agent;
        if (matchesFleetScope(updated, scope)) {
          setDetailState((prev) => {
            if (prev === null || prev.key !== targetKey) {
              return prev;
            }
            return {
              ...prev,
              fleetStates: upsertFleetAgent(prev.fleetStates, updated, scope),
            };
          });
        }
        return;
      }

      if (frame.type === SSE_EVENT_TELEMETRY_EVENT) {
        const { record } = frame.data;
        if (
          matchesFleetScope({ repo: record.repo, agent: record.agent }, scope)
        ) {
          setDetailState((prev) => {
            if (prev === null || prev.key !== targetKey) {
              return prev;
            }
            return {
              ...prev,
              events: prependLiveAgentEvent(prev.events, frame.data),
            };
          });
        }
      }
    });
  }, [subscribeToStream, filters.repo, agent, currentScopeKey]);

  const handleLoadMore = useCallback(() => {
    if (
      agent.length === 0 ||
      currentScopeKey === null ||
      !isCurrentLoaded ||
      activeSnapshotSeq === 0 ||
      activeSnapshotSeq !== appliedSnapshotSeqRef.current ||
      activeNextCursor === null ||
      activeNextCursor.length === 0 ||
      activeIsLoadingMore
    ) {
      return;
    }
    const targetKey = currentScopeKey;
    const snapshotSeq = activeSnapshotSeq;
    const loadMoreSeq = loadMoreSeqRef.current + 1;
    loadMoreSeqRef.current = loadMoreSeq;
    const bounds = activeSnapshotBounds ?? getTimeBounds();
    const cursor = activeNextCursor;

    setDetailState((prev) =>
      prev !== null &&
      prev.key === targetKey &&
      prev.snapshotSeq === snapshotSeq
        ? { ...prev, isLoadingMore: true, loadMoreError: null }
        : prev,
    );

    void fetchAgentActivity(
      agent,
      filters.repo,
      bounds.from,
      bounds.to,
      cursor,
    ).then((result) => {
      if (
        !activeRef.current ||
        currentScopeKeyRef.current !== targetKey ||
        appliedSnapshotSeqRef.current !== snapshotSeq
      ) {
        return;
      }
      const isLatestLoadMore = loadMoreSeqRef.current === loadMoreSeq;
      const { data, errorMessage } = result;
      setDetailState((prev) => {
        if (
          prev === null ||
          prev.key !== targetKey ||
          prev.snapshotSeq !== snapshotSeq
        ) {
          return prev;
        }
        if (data !== null) {
          return {
            ...prev,
            events: appendPaginatedAgentEvents(prev.events, data.recent_events),
            nextCursor: data.next_cursor ?? null,
            loadMoreError: null,
            isLoadingMore: isLatestLoadMore ? false : prev.isLoadingMore,
          };
        }
        return {
          ...prev,
          loadMoreError: errorMessage ?? "Unable to load older agent events",
          isLoadingMore: isLatestLoadMore ? false : prev.isLoadingMore,
        };
      });
    });
  }, [
    agent,
    currentScopeKey,
    isCurrentLoaded,
    activeSnapshotSeq,
    activeNextCursor,
    activeIsLoadingMore,
    activeSnapshotBounds,
    filters.repo,
    getTimeBounds,
  ]);

  const handleRetry = useCallback(() => {
    setDetailState((prev) =>
      prev !== null && prev.key === currentScopeKey && prev.totals !== null
        ? { ...prev, errorMessage: null }
        : null,
    );
    void loadActivity();
    void telemetry.refresh();
  }, [currentScopeKey, loadActivity, telemetry]);

  const sortedFleetStates = useMemo(
    () => sortFleetAgents(activeFleetStates),
    [activeFleetStates],
  );
  const showRepoBadge = filters.repo === null;

  if (agent.length === 0) {
    return (
      <StateNotice
        kind="empty"
        title="Missing agent identity"
        description="Select an agent from the Agents roster to inspect its cross-repository activity."
      />
    );
  }

  return (
    <div className={styles["page"]}>
      <header className={styles["header"]}>
        <div>
          <div className={styles["titleRow"]}>
            <h1 className={styles["title"]}>{agent}</h1>
            {activeTotals !== null || activeFleetStates.length > 0 ? (
              <StatusPill status={overallStatus} />
            ) : null}
          </div>
          <div className={styles["description"]}>
            <span>Cross-repository live status, metrics, and work history</span>
            <span>·</span>
            {filters.repo !== null ? (
              <RepoBadge repo={filters.repo} />
            ) : (
              <span>All repositories</span>
            )}
          </div>
        </div>
        <Link
          to={buildTabHref("/agents", searchParams)}
          className={styles["backLink"]}
        >
          Back to Agents
        </Link>
      </header>

      {isLoading && activeTotals === null ? (
        <StateNotice
          kind="loading"
          title="Loading agent activity"
          description={`Fetching cross-repository activity for ${agent}.`}
        />
      ) : activeErrorMessage !== null && activeTotals === null ? (
        <StateNotice
          kind="error"
          title="Unable to load agent activity"
          description={activeErrorMessage}
          onRetry={handleRetry}
        />
      ) : (
        <>
          {activeErrorMessage !== null ? (
            <StateNotice
              kind="error"
              title="Activity refresh failed"
              description={activeErrorMessage}
              onRetry={handleRetry}
            />
          ) : null}

          <Panel
            title="Live Status Across Repositories"
            subtitle="Per-(repo, agent) runner instances with live elapsed stage timers"
            actions={
              <span className={styles["countBadge"]}>
                {`${sortedFleetStates.length} ${sortedFleetStates.length === 1 ? "instance" : "instances"}`}
              </span>
            }
          >
            {sortedFleetStates.length === 0 ? (
              <StateNotice
                kind="empty"
                title="No live runner instances reporting"
                description={
                  filters.repo !== null
                    ? `No live heartbeat snapshots for ${agent} in ${filters.repo}.`
                    : `No live heartbeat snapshots currently reported for ${agent}.`
                }
              />
            ) : (
              <div className={styles["liveStack"]}>
                {sortedFleetStates.map((entry) => (
                  <AgentLiveStatusStrip
                    key={`${entry.repo}::${entry.agent}`}
                    entry={entry}
                    onSelectRepo={setRepo}
                  />
                ))}
              </div>
            )}
          </Panel>

          {activeTotals !== null ? (
            <section
              className={styles["metricsGrid"]}
              aria-label="Aggregate agent metrics"
            >
              <div className={styles["metricCard"]}>
                <span className={styles["metricLabel"]}>Authored issues</span>
                <span className={styles["metricValue"]}>
                  {formatCount(activeTotals.authored_issues)}
                </span>
              </div>
              <div className={styles["metricCard"]}>
                <span className={styles["metricLabel"]}>Merged PRs</span>
                <span className={styles["metricValue"]}>
                  {formatCount(activeTotals.merged_prs)}
                </span>
              </div>
              <div className={styles["metricCard"]}>
                <span className={styles["metricLabel"]}>Stage 4 reviews</span>
                <span className={styles["metricValue"]}>
                  {formatCount(activeTotals.reviews_submitted)}
                </span>
              </div>
              <div className={styles["metricCard"]}>
                <span className={styles["metricLabel"]}>Escalations</span>
                <span className={styles["metricValue"]}>
                  {formatCount(activeTotals.escalations)}
                </span>
              </div>
              <div className={styles["metricCard"]}>
                <span className={styles["metricLabel"]}>Active execution</span>
                <span className={styles["metricValue"]}>
                  {formatElapsedDuration(activeTotals.active_execution_ms)}
                </span>
              </div>
              <div className={styles["metricCard"]}>
                <span className={styles["metricLabel"]}>AI credits</span>
                <span className={styles["metricValue"]}>
                  {formatAiCredits(activeTotals.total_ai_credits)}
                </span>
                <span
                  className={styles["metricSubtext"]}
                  title={`${formatCount(activeTotals.total_input_tokens)} input / ${formatCount(activeTotals.total_output_tokens)} output tokens`}
                >
                  {`${formatCompactTokens(activeTotals.total_input_tokens)} in / ${formatCompactTokens(activeTotals.total_output_tokens)} out`}
                </span>
              </div>
            </section>
          ) : null}

          <Panel
            title="Per-Repository Breakdown"
            subtitle="Throughput, reviews, escalations, active time, and AI usage per repository"
            actions={
              <span className={styles["countBadge"]}>
                {`${activeRepos.length} ${activeRepos.length === 1 ? "repo" : "repos"}`}
              </span>
            }
            flush
          >
            {activeRepos.length === 0 ? (
              <div className={styles["emptyWrap"]}>
                <StateNotice
                  kind="empty"
                  title="No repository activity in this time window"
                  description="No per-repository metrics were recorded for this agent in the selected scope."
                />
              </div>
            ) : (
              <DataTable caption="Per-repository agent metrics">
                <thead>
                  <tr>
                    <th scope="col">Repository</th>
                    <th scope="col" className={dataTableClasses.numeric}>
                      Authored
                    </th>
                    <th scope="col" className={dataTableClasses.numeric}>
                      Merged PRs
                    </th>
                    <th scope="col" className={dataTableClasses.numeric}>
                      Reviews
                    </th>
                    <th scope="col" className={dataTableClasses.numeric}>
                      Escalations
                    </th>
                    <th scope="col" className={dataTableClasses.numeric}>
                      Active time
                    </th>
                    <th scope="col" className={dataTableClasses.numeric}>
                      AI credits
                    </th>
                    <th scope="col" className={dataTableClasses.numeric}>
                      Tokens (in / out)
                    </th>
                    <th scope="col">Last seen</th>
                  </tr>
                </thead>
                <tbody>
                  {activeRepos.map((row) => (
                    <tr key={row.repo}>
                      <td>
                        <RepoBadge repo={row.repo} onSelect={setRepo} />
                      </td>
                      <td className={dataTableClasses.numeric}>
                        {formatCount(row.authored_issues)}
                      </td>
                      <td className={dataTableClasses.numeric}>
                        {formatCount(row.merged_prs)}
                      </td>
                      <td className={dataTableClasses.numeric}>
                        {formatCount(row.reviews_submitted)}
                      </td>
                      <td className={dataTableClasses.numeric}>
                        {formatCount(row.escalations)}
                      </td>
                      <td className={dataTableClasses.numeric}>
                        {formatElapsedDuration(row.active_execution_ms)}
                      </td>
                      <td className={dataTableClasses.numeric}>
                        {formatAiCredits(row.total_ai_credits)}
                      </td>
                      <td
                        className={dataTableClasses.numeric}
                        title={`${formatCount(row.total_input_tokens)} input / ${formatCount(row.total_output_tokens)} output`}
                      >
                        {`${formatCompactTokens(row.total_input_tokens)} / ${formatCompactTokens(row.total_output_tokens)}`}
                      </td>
                      <td className={dataTableClasses.mono}>
                        {row.last_seen_at !== undefined &&
                        row.last_seen_at !== null ? (
                          <time
                            dateTime={row.last_seen_at}
                            title={formatCompactUtc(row.last_seen_at)}
                          >
                            {formatRelativeTime(row.last_seen_at)}
                          </time>
                        ) : (
                          <span className={styles["muted"]}>—</span>
                        )}
                      </td>
                    </tr>
                  ))}
                </tbody>
              </DataTable>
            )}
          </Panel>

          <Panel
            title="Unified Work History"
            subtitle="Participated issues and pull requests across repositories"
            actions={
              <span className={styles["countBadge"]}>
                {`${activeRecentIssues.length} ${activeRecentIssues.length === 1 ? "item" : "items"}`}
              </span>
            }
            flush
          >
            {activeRecentIssues.length === 0 ? (
              <div className={styles["emptyWrap"]}>
                <StateNotice
                  kind="empty"
                  title="No participated issues or pull requests"
                  description="Issues authored or peer-reviewed by this agent in the selected scope will appear here."
                />
              </div>
            ) : (
              <DataTable caption="Unified cross-repository work history">
                <thead>
                  <tr>
                    <th scope="col">Repository</th>
                    <th scope="col">Issue</th>
                    <th scope="col">Pull request</th>
                    <th scope="col">Role</th>
                    <th scope="col">Status</th>
                    <th scope="col">Updated</th>
                  </tr>
                </thead>
                <tbody>
                  {activeRecentIssues.map((item) => {
                    const role = resolveParticipationRole(item.roles);
                    const prNumber =
                      item.pr_number !== undefined &&
                      item.pr_number !== null &&
                      isPositiveInteger(item.pr_number)
                        ? item.pr_number
                        : null;

                    return (
                      <tr key={item.issue_trace_id}>
                        <td>
                          <RepoBadge repo={item.repo} onSelect={setRepo} />
                        </td>
                        <td>
                          <span className={styles["issueCell"]}>
                            <Link
                              to={buildIssuePath(item.issue_number, item.repo)}
                              className={styles["issueLink"]}
                            >
                              {`#${item.issue_number}`}
                            </Link>
                            <ExternalGitHubLink
                              target={{
                                kind: "issue",
                                repo: item.repo,
                                number: item.issue_number,
                              }}
                              {...(styles["externalHint"] !== undefined
                                ? { className: styles["externalHint"] }
                                : {})}
                            >
                              GitHub
                            </ExternalGitHubLink>
                          </span>
                        </td>
                        <td className={dataTableClasses.mono}>
                          {prNumber !== null ? (
                            <ExternalGitHubLink
                              target={{
                                kind: "pr",
                                repo: item.repo,
                                number: prNumber,
                              }}
                            />
                          ) : (
                            <span className={styles["muted"]}>—</span>
                          )}
                        </td>
                        <td>
                          <span
                            className={cx(
                              styles["roleBadge"],
                              ROLE_CLASS_NAMES[role],
                            )}
                          >
                            {role}
                          </span>
                        </td>
                        <td>
                          <span className={styles["lifecycleBadge"]}>
                            {formatIssueLifecycleStatus(item.status)}
                          </span>
                        </td>
                        <td className={dataTableClasses.mono}>
                          <time
                            dateTime={item.updated_at}
                            title={formatCompactUtc(item.updated_at)}
                          >
                            {formatRelativeTime(item.updated_at)}
                          </time>
                        </td>
                      </tr>
                    );
                  })}
                </tbody>
              </DataTable>
            )}
          </Panel>

          <Panel
            title="Agent Event Feed"
            subtitle="Chronological runner events emitted by this agent (live-updated via SSE)"
            actions={
              <span
                className={styles["countBadge"]}
                data-testid="agent-event-count"
              >
                {`${activeEvents.length} ${activeEvents.length === 1 ? "event" : "events"}`}
              </span>
            }
            flush
          >
            {activeEvents.length === 0 ? (
              <div className={styles["emptyWrap"]}>
                <StateNotice
                  kind="empty"
                  title="No runner events in this scope"
                  description="Runner events emitted by this agent will appear here as they are recorded or streamed."
                />
              </div>
            ) : (
              <>
                <ol
                  className={styles["eventList"]}
                  aria-label="Chronological agent events"
                >
                  {activeEvents.map((entry) => {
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
                            LEVEL_CLASS_NAMES[record.level],
                          )}
                        >
                          {record.level}
                        </span>

                        {showRepoBadge ? (
                          <RepoBadge repo={record.repo} onSelect={setRepo} />
                        ) : null}

                        {record.stage !== undefined && record.stage !== null ? (
                          <span className={styles["stageTag"]}>
                            {formatStageLabel(record.stage)}
                          </span>
                        ) : null}

                        <span className={styles["eventName"]}>
                          {record.event}
                        </span>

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

                {activeNextCursor !== null || activeLoadMoreError !== null ? (
                  <div className={styles["paginationFooter"]}>
                    {activeLoadMoreError !== null ? (
                      <p className={styles["loadMoreError"]} role="alert">
                        {activeLoadMoreError}
                      </p>
                    ) : (
                      <span className={styles["muted"]}>
                        More historical events are available.
                      </span>
                    )}
                    {activeNextCursor !== null ? (
                      <button
                        type="button"
                        className={styles["loadMoreButton"]}
                        disabled={activeIsLoadingMore}
                        onClick={handleLoadMore}
                      >
                        {activeIsLoadingMore
                          ? "Loading older events…"
                          : "Load older events"}
                      </button>
                    ) : null}
                  </div>
                ) : null}
              </>
            )}
          </Panel>
        </>
      )}
    </div>
  );
}
