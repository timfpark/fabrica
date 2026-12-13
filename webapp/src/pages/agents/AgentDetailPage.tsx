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

  const [overallStatus, setOverallStatus] =
    useState<FleetAgentStatus>("offline");
  const [fleetStates, setFleetStates] = useState<ReadonlyArray<FleetAgentView>>(
    [],
  );
  const [totals, setTotals] = useState<AgentActivityTotals | null>(null);
  const [repos, setRepos] = useState<ReadonlyArray<AgentRepoActivitySummary>>(
    [],
  );
  const [recentIssues, setRecentIssues] = useState<
    ReadonlyArray<AgentIssueWorkItem>
  >([]);
  const [events, setEvents] = useState<ReadonlyArray<StoredTelemetryEvent>>([]);
  const [nextCursor, setNextCursor] = useState<string | null>(null);

  const [isLoading, setIsLoading] = useState<boolean>(true);
  const [isLoadingMore, setIsLoadingMore] = useState<boolean>(false);
  const [errorMessage, setErrorMessage] = useState<string | null>(null);
  const [loadMoreError, setLoadMoreError] = useState<string | null>(null);

  const activeRef = useRef<boolean>(true);
  const requestSeqRef = useRef<number>(0);
  const loadMoreSeqRef = useRef<number>(0);
  const snapshotBoundsRef = useRef<TimeBounds | null>(null);

  const applySnapshot = useCallback(
    (
      requestSeq: number,
      bounds: TimeBounds,
      result: AgentActivityFetchResult,
    ): void => {
      if (!activeRef.current || requestSeqRef.current !== requestSeq) {
        return;
      }
      if (result.data !== null) {
        setOverallStatus(result.data.overall_status);
        setFleetStates(result.data.fleet_states);
        setTotals(result.data.totals);
        setRepos(result.data.repos);
        setRecentIssues(result.data.recent_issues);
        setEvents(result.data.recent_events);
        setNextCursor(result.data.next_cursor ?? null);
        snapshotBoundsRef.current = bounds;
        setIsLoadingMore(false);
        setLoadMoreError(null);
      }
      setErrorMessage(result.errorMessage);
      setIsLoading(false);
    },
    [],
  );

  const loadActivity = useCallback((): Promise<void> => {
    if (agent.length === 0) {
      return Promise.resolve();
    }
    const requestSeq = requestSeqRef.current + 1;
    requestSeqRef.current = requestSeq;
    const bounds = getTimeBounds();
    return fetchAgentActivity(agent, filters.repo, bounds.from, bounds.to).then(
      (result) => {
        applySnapshot(requestSeq, bounds, result);
      },
    );
  }, [agent, filters.repo, getTimeBounds, applySnapshot]);

  useEffect(() => {
    activeRef.current = true;
    void loadActivity();
    return () => {
      activeRef.current = false;
    };
  }, [loadActivity]);

  useEffect(() => {
    return subscribeToRefresh((reason) => {
      if (reason === "initial" || reason === "scope_change") {
        return;
      }
      void loadActivity();
    });
  }, [subscribeToRefresh, loadActivity]);

  useEffect(() => {
    if (agent.length === 0) {
      return undefined;
    }
    const scope = { repo: filters.repo, agent };
    return subscribeToStream((frame) => {
      if (frame.type === SSE_EVENT_FLEET_UPDATED) {
        const updated = frame.data.agent;
        if (matchesFleetScope(updated, scope)) {
          setFleetStates((previous) => {
            const next = upsertFleetAgent(previous, updated, scope);
            setOverallStatus(rollupFleetStatus(next, updated.status));
            return next;
          });
        }
        return;
      }

      if (frame.type === SSE_EVENT_TELEMETRY_EVENT) {
        const { record } = frame.data;
        if (
          matchesFleetScope({ repo: record.repo, agent: record.agent }, scope)
        ) {
          setEvents((previous) => prependLiveAgentEvent(previous, frame.data));
        }
      }
    });
  }, [subscribeToStream, filters.repo, agent]);

  const handleLoadMore = useCallback(() => {
    if (
      agent.length === 0 ||
      nextCursor === null ||
      nextCursor.length === 0 ||
      isLoadingMore
    ) {
      return;
    }
    const requestSeq = requestSeqRef.current;
    const loadMoreSeq = loadMoreSeqRef.current + 1;
    loadMoreSeqRef.current = loadMoreSeq;
    const bounds = snapshotBoundsRef.current ?? getTimeBounds();
    setIsLoadingMore(true);
    setLoadMoreError(null);

    void fetchAgentActivity(
      agent,
      filters.repo,
      bounds.from,
      bounds.to,
      nextCursor,
    ).then((result) => {
      if (!activeRef.current) {
        return;
      }
      if (requestSeqRef.current !== requestSeq) {
        if (loadMoreSeqRef.current === loadMoreSeq) {
          setIsLoadingMore(false);
        }
        return;
      }
      if (result.data !== null) {
        setEvents((previous) =>
          appendPaginatedAgentEvents(previous, result.data!.recent_events),
        );
        setNextCursor(result.data.next_cursor ?? null);
        setLoadMoreError(null);
      } else {
        setLoadMoreError(
          result.errorMessage ?? "Unable to load older agent events",
        );
      }
      if (loadMoreSeqRef.current === loadMoreSeq) {
        setIsLoadingMore(false);
      }
    });
  }, [agent, nextCursor, isLoadingMore, filters.repo, getTimeBounds]);

  const handleRetry = useCallback(() => {
    setIsLoading(true);
    void loadActivity();
    void telemetry.refresh();
  }, [loadActivity, telemetry]);

  const sortedFleetStates = useMemo(
    () => sortFleetAgents(fleetStates),
    [fleetStates],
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
            {totals !== null || fleetStates.length > 0 ? (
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

      {isLoading && totals === null ? (
        <StateNotice
          kind="loading"
          title="Loading agent activity"
          description={`Fetching cross-repository activity for ${agent}.`}
        />
      ) : errorMessage !== null && totals === null ? (
        <StateNotice
          kind="error"
          title="Unable to load agent activity"
          description={errorMessage}
          onRetry={handleRetry}
        />
      ) : (
        <>
          {errorMessage !== null ? (
            <StateNotice
              kind="error"
              title="Activity refresh failed"
              description={errorMessage}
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

          {totals !== null ? (
            <section
              className={styles["metricsGrid"]}
              aria-label="Aggregate agent metrics"
            >
              <div className={styles["metricCard"]}>
                <span className={styles["metricLabel"]}>Authored issues</span>
                <span className={styles["metricValue"]}>
                  {formatCount(totals.authored_issues)}
                </span>
              </div>
              <div className={styles["metricCard"]}>
                <span className={styles["metricLabel"]}>Merged PRs</span>
                <span className={styles["metricValue"]}>
                  {formatCount(totals.merged_prs)}
                </span>
              </div>
              <div className={styles["metricCard"]}>
                <span className={styles["metricLabel"]}>Stage 4 reviews</span>
                <span className={styles["metricValue"]}>
                  {formatCount(totals.reviews_submitted)}
                </span>
              </div>
              <div className={styles["metricCard"]}>
                <span className={styles["metricLabel"]}>Escalations</span>
                <span className={styles["metricValue"]}>
                  {formatCount(totals.escalations)}
                </span>
              </div>
              <div className={styles["metricCard"]}>
                <span className={styles["metricLabel"]}>Active execution</span>
                <span className={styles["metricValue"]}>
                  {formatElapsedDuration(totals.active_execution_ms)}
                </span>
              </div>
              <div className={styles["metricCard"]}>
                <span className={styles["metricLabel"]}>AI credits</span>
                <span className={styles["metricValue"]}>
                  {formatAiCredits(totals.total_ai_credits)}
                </span>
                <span
                  className={styles["metricSubtext"]}
                  title={`${formatCount(totals.total_input_tokens)} input / ${formatCount(totals.total_output_tokens)} output tokens`}
                >
                  {`${formatCompactTokens(totals.total_input_tokens)} in / ${formatCompactTokens(totals.total_output_tokens)} out`}
                </span>
              </div>
            </section>
          ) : null}

          <Panel
            title="Per-Repository Breakdown"
            subtitle="Throughput, reviews, escalations, active time, and AI usage per repository"
            actions={
              <span className={styles["countBadge"]}>
                {`${repos.length} ${repos.length === 1 ? "repo" : "repos"}`}
              </span>
            }
            flush
          >
            {repos.length === 0 ? (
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
                  {repos.map((row) => (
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
                {`${recentIssues.length} ${recentIssues.length === 1 ? "item" : "items"}`}
              </span>
            }
            flush
          >
            {recentIssues.length === 0 ? (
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
                  {recentIssues.map((item) => {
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
                {`${events.length} ${events.length === 1 ? "event" : "events"}`}
              </span>
            }
            flush
          >
            {events.length === 0 ? (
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
                  {events.map((entry) => {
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

                {nextCursor !== null || loadMoreError !== null ? (
                  <div className={styles["paginationFooter"]}>
                    {loadMoreError !== null ? (
                      <p className={styles["loadMoreError"]} role="alert">
                        {loadMoreError}
                      </p>
                    ) : (
                      <span className={styles["muted"]}>
                        More historical events are available.
                      </span>
                    )}
                    {nextCursor !== null ? (
                      <button
                        type="button"
                        className={styles["loadMoreButton"]}
                        disabled={isLoadingMore}
                        onClick={handleLoadMore}
                      >
                        {isLoadingMore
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
