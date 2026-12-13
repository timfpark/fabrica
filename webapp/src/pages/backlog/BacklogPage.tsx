import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Link } from "react-router";
import { apiClient } from "../../api/client";
import {
  SSE_EVENT_FLEET_UPDATED,
  SSE_EVENT_LIFECYCLE_UPDATED,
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
import {
  formatCompactUtc,
  formatDurationMs,
  formatPercent,
} from "../../lib/format";
import { isPositiveInteger } from "../../lib/githubLinks";
import { buildAgentPath, buildIssuePath } from "../../lib/routes";
import { useShell } from "../../shell/ShellContext";
import { formatIssueLifecycleStatus } from "../issues/issueHelpers";
import { formatInteger } from "../kpis/kpiHelpers";
import {
  BACKLOG_ISSUES_LIMIT_PER_STATUS,
  BACKLOG_QUEUE_STATUSES,
  buildAgentSlotBreakdown,
  computeIssueWaitInfo,
  formatWaitDuration,
  groupConwipByRepository,
  isBacklogQueueStatus,
  mergeQueueIssuePages,
  sumActiveAgentSlots,
  upsertFleetAgent,
  upsertQueueIssue,
} from "./backlogHelpers";
import type {
  BacklogQueueStatus,
  FleetAgentView,
  IssueLifecycleSummary,
  KpisSummaryResponse,
  LocksHealthResponse,
} from "./backlogHelpers";
import styles from "./BacklogPage.module.css";

interface BacklogSnapshotResult {
  readonly summary: KpisSummaryResponse | null;
  readonly summaryError: string | null;
  readonly fleetAgents: ReadonlyArray<FleetAgentView> | null;
  readonly fleetError: string | null;
  readonly locksHealth: LocksHealthResponse | null;
  readonly locksError: string | null;
  readonly queueIssues: ReadonlyArray<IssueLifecycleSummary> | null;
  readonly issuesError: string | null;
}

const QUEUE_STATUS_BADGE_CLASSES: Readonly<
  Record<BacklogQueueStatus, string | undefined>
> = {
  in_progress: styles["statusInProgress"],
  awaiting_review: styles["statusAwaitingReview"],
  awaiting_human_merge: styles["statusAwaitingHumanMerge"],
  escalated: styles["statusEscalated"],
};

async function fetchKpisSummary(
  repo: string | null,
  from: string,
  to: string,
): Promise<{
  readonly data: KpisSummaryResponse | null;
  readonly error: string | null;
}> {
  const query: { repo?: string; from?: string; to?: string } = { from, to };
  if (repo !== null) {
    query.repo = repo;
  }

  try {
    const result = await apiClient.GET("/v1/kpis/summary", {
      params: { query },
    });
    if (result.data !== undefined) {
      return { data: result.data, error: null };
    }
    return {
      data: null,
      error: `Unable to load KPI summary (HTTP ${result.response.status})`,
    };
  } catch {
    return {
      data: null,
      error: "Unable to reach /v1/kpis/summary telemetry endpoint",
    };
  }
}

async function fetchFleetAgents(repo: string | null): Promise<{
  readonly data: ReadonlyArray<FleetAgentView> | null;
  readonly error: string | null;
}> {
  const query: { repo?: string } = {};
  if (repo !== null) {
    query.repo = repo;
  }

  try {
    const result = await apiClient.GET("/v1/fleet/agents", {
      params: { query },
    });
    if (result.data !== undefined) {
      return { data: result.data.agents, error: null };
    }
    return {
      data: null,
      error: `Unable to load fleet agents (HTTP ${result.response.status})`,
    };
  } catch {
    return {
      data: null,
      error: "Unable to reach /v1/fleet/agents telemetry endpoint",
    };
  }
}

async function fetchLocksHealth(
  repo: string | null,
  from: string,
  to: string,
): Promise<{
  readonly data: LocksHealthResponse | null;
  readonly error: string | null;
}> {
  const query: { repo?: string; from?: string; to?: string } = { from, to };
  if (repo !== null) {
    query.repo = repo;
  }

  try {
    const result = await apiClient.GET("/v1/locks/health", {
      params: { query },
    });
    if (result.data !== undefined) {
      return { data: result.data, error: null };
    }
    return {
      data: null,
      error: `Unable to load lock health (HTTP ${result.response.status})`,
    };
  } catch {
    return {
      data: null,
      error: "Unable to reach /v1/locks/health telemetry endpoint",
    };
  }
}

async function fetchQueueIssues(
  repo: string | null,
  from: string,
  to: string,
): Promise<{
  readonly data: ReadonlyArray<IssueLifecycleSummary> | null;
  readonly error: string | null;
}> {
  const statusResults = await Promise.all(
    BACKLOG_QUEUE_STATUSES.map(async (status) => {
      const query: {
        repo?: string;
        status: BacklogQueueStatus;
        from?: string;
        to?: string;
        limit: number;
      } = {
        status,
        from,
        to,
        limit: BACKLOG_ISSUES_LIMIT_PER_STATUS,
      };
      if (repo !== null) {
        query.repo = repo;
      }

      try {
        const result = await apiClient.GET("/v1/issues", {
          params: { query },
        });
        if (result.data !== undefined) {
          return { issues: result.data.issues, error: null };
        }
        return {
          issues: null,
          error: `Unable to load ${status} issues (HTTP ${result.response.status})`,
        };
      } catch {
        return {
          issues: null,
          error: "Unable to reach /v1/issues telemetry endpoint",
        };
      }
    }),
  );

  const succeededPages: ReadonlyArray<IssueLifecycleSummary>[] = [];
  let firstError: string | null = null;
  for (const res of statusResults) {
    if (res.issues !== null) {
      succeededPages.push(res.issues);
    } else if (firstError === null && res.error !== null) {
      firstError = res.error;
    }
  }

  if (succeededPages.length === 0) {
    return {
      data: null,
      error: firstError ?? "Unable to load in-flight issue queue",
    };
  }

  return {
    data: mergeQueueIssuePages(succeededPages),
    error: firstError,
  };
}

async function fetchBacklogSnapshot(
  repo: string | null,
  from: string,
  to: string,
): Promise<BacklogSnapshotResult> {
  const [summaryResult, fleetResult, locksResult, issuesResult] =
    await Promise.all([
      fetchKpisSummary(repo, from, to),
      fetchFleetAgents(repo),
      fetchLocksHealth(repo, from, to),
      fetchQueueIssues(repo, from, to),
    ]);

  return {
    summary: summaryResult.data,
    summaryError: summaryResult.error,
    fleetAgents: fleetResult.data,
    fleetError: fleetResult.error,
    locksHealth: locksResult.data,
    locksError: locksResult.error,
    queueIssues: issuesResult.data,
    issuesError: issuesResult.error,
  };
}

export function BacklogPage() {
  const {
    filters,
    searchParams,
    timeBounds,
    telemetry,
    subscribeToStream,
    subscribeToRefresh,
  } = useShell();

  const [summary, setSummary] = useState<KpisSummaryResponse | null>(null);
  const [summaryError, setSummaryError] = useState<string | null>(null);
  const [fleetAgents, setFleetAgents] =
    useState<ReadonlyArray<FleetAgentView> | null>(null);
  const [fleetError, setFleetError] = useState<string | null>(null);
  const [locksHealth, setLocksHealth] = useState<LocksHealthResponse | null>(
    null,
  );
  const [locksError, setLocksError] = useState<string | null>(null);
  const [queueIssues, setQueueIssues] =
    useState<ReadonlyArray<IssueLifecycleSummary> | null>(null);
  const [issuesError, setIssuesError] = useState<string | null>(null);
  const [isLoading, setIsLoading] = useState<boolean>(true);
  const [snapshotNowMs, setSnapshotNowMs] = useState<number>(() => Date.now());

  const activeRef = useRef<boolean>(true);
  const requestSeqRef = useRef<number>(0);

  const applySnapshot = useCallback(
    (requestSeq: number, snapshot: BacklogSnapshotResult): void => {
      if (!activeRef.current || requestSeqRef.current !== requestSeq) {
        return;
      }
      if (snapshot.summary !== null) {
        setSummary(snapshot.summary);
      }
      setSummaryError(snapshot.summaryError);
      if (snapshot.fleetAgents !== null) {
        setFleetAgents(snapshot.fleetAgents);
      }
      setFleetError(snapshot.fleetError);
      if (snapshot.locksHealth !== null) {
        setLocksHealth(snapshot.locksHealth);
      }
      setLocksError(snapshot.locksError);
      if (snapshot.queueIssues !== null) {
        setQueueIssues(snapshot.queueIssues);
      }
      setIssuesError(snapshot.issuesError);
      setSnapshotNowMs(Date.now());
      setIsLoading(false);
    },
    [],
  );

  const loadBacklog = useCallback((): Promise<void> => {
    const requestSeq = requestSeqRef.current + 1;
    requestSeqRef.current = requestSeq;
    return fetchBacklogSnapshot(
      filters.repo,
      timeBounds.from,
      timeBounds.to,
    ).then((snapshot) => {
      applySnapshot(requestSeq, snapshot);
    });
  }, [filters.repo, timeBounds.from, timeBounds.to, applySnapshot]);

  useEffect(() => {
    activeRef.current = true;
    void loadBacklog();
    return () => {
      activeRef.current = false;
    };
  }, [loadBacklog]);

  useEffect(() => {
    return subscribeToRefresh((reason) => {
      if (reason === "initial" || reason === "scope_change") {
        return;
      }
      void loadBacklog();
    });
  }, [subscribeToRefresh, loadBacklog]);

  useEffect(() => {
    return subscribeToStream((frame) => {
      if (frame.type === SSE_EVENT_FLEET_UPDATED) {
        const updated = frame.data.agent;
        if (filters.repo !== null && updated.repo !== filters.repo) {
          return;
        }
        setFleetAgents((previous) =>
          previous !== null ? upsertFleetAgent(previous, updated) : [updated],
        );
        return;
      }
      if (frame.type === SSE_EVENT_LIFECYCLE_UPDATED) {
        const updated = frame.data.lifecycle;
        if (filters.repo !== null && updated.repo !== filters.repo) {
          return;
        }
        setQueueIssues((previous) =>
          previous !== null
            ? upsertQueueIssue(previous, updated)
            : upsertQueueIssue([], updated),
        );
      }
    });
  }, [subscribeToStream, filters.repo]);

  const handleRetry = useCallback(() => {
    setIsLoading(true);
    void loadBacklog();
    void telemetry.refresh();
  }, [loadBacklog, telemetry]);

  const safeFleetAgents = useMemo(() => fleetAgents ?? [], [fleetAgents]);
  const safeQueueIssues = useMemo(() => queueIssues ?? [], [queueIssues]);

  const repoConwipRows = useMemo(
    () => groupConwipByRepository(safeFleetAgents, safeQueueIssues),
    [safeFleetAgents, safeQueueIssues],
  );

  const agentSlots = useMemo(
    () => buildAgentSlotBreakdown(safeFleetAgents),
    [safeFleetAgents],
  );

  const totalActiveAgentSlots = useMemo(
    () => sumActiveAgentSlots(safeFleetAgents),
    [safeFleetAgents],
  );

  const inFlightCount = useMemo(
    () =>
      safeQueueIssues.filter(
        (issue) =>
          issue.status === "in_progress" || issue.status === "awaiting_review",
      ).length,
    [safeQueueIssues],
  );

  const humanHandoffCount = useMemo(
    () =>
      safeQueueIssues.filter(
        (issue) =>
          issue.status === "awaiting_human_merge" ||
          issue.status === "escalated",
      ).length,
    [safeQueueIssues],
  );

  const totalAnomalies =
    summary !== null
      ? summary.backlog_row_malformed_count +
        summary.backlog_prerequisite_anomaly_count
      : 0;

  const isAllReposMode = filters.repo === null;
  const allDataMissing =
    summary === null &&
    fleetAgents === null &&
    locksHealth === null &&
    queueIssues === null;
  const allFailed =
    allDataMissing &&
    summaryError !== null &&
    fleetError !== null &&
    locksError !== null &&
    issuesError !== null;

  return (
    <div className={styles["page"]}>
      <header className={styles["header"]}>
        <div>
          <h1 className={styles["title"]}>Backlog & CONWIP</h1>
          <p className={styles["description"]}>
            {filters.repo !== null ? (
              <>
                <span>Read-only CONWIP, queue, and lock diagnostics for</span>
                <RepoBadge repo={filters.repo} />
              </>
            ) : (
              <span>
                Read-only CONWIP, in-flight queue, and lock diagnostics across
                all repositories
              </span>
            )}
          </p>
        </div>
      </header>

      {isLoading && allDataMissing ? (
        <StateNotice
          kind="loading"
          title="Loading backlog and CONWIP telemetry"
          description="Fetching active CONWIP counts, fleet slots, in-flight issues, and lock health from /v1/kpis/summary, /v1/fleet/agents, /v1/issues, and /v1/locks/health."
        />
      ) : allFailed ? (
        <StateNotice
          kind="error"
          title="Unable to load backlog telemetry"
          description="All backlog telemetry endpoints (/v1/kpis/summary, /v1/fleet/agents, /v1/issues, /v1/locks/health) failed to respond."
          onRetry={handleRetry}
        />
      ) : (
        <>
          <section
            className={styles["metricsGrid"]}
            aria-label="Backlog and CONWIP summary"
          >
            <div
              className={styles["metricCard"]}
              data-testid="backlog-active-conwip"
            >
              <span className={styles["metricLabel"]}>Active CONWIP</span>
              <span className={styles["metricValue"]}>
                {summary !== null ? formatInteger(summary.active_conwip) : "—"}
              </span>
              <span className={styles["metricSubtext"]}>
                active count (cap not in DTO)
              </span>
            </div>

            <div
              className={styles["metricCard"]}
              data-testid="backlog-active-slots"
            >
              <span className={styles["metricLabel"]}>Active Agent Slots</span>
              <span className={styles["metricValue"]}>
                {fleetAgents !== null
                  ? formatInteger(totalActiveAgentSlots)
                  : "—"}
              </span>
              <span className={styles["metricSubtext"]}>
                {`${formatInteger(agentSlots.length)} ${agentSlots.length === 1 ? "agent" : "agents"}`}
              </span>
            </div>

            <div
              className={styles["metricCard"]}
              data-testid="backlog-in-flight-count"
            >
              <span className={styles["metricLabel"]}>In-Flight Issues</span>
              <span className={styles["metricValue"]}>
                {queueIssues !== null ? formatInteger(inFlightCount) : "—"}
              </span>
              <span className={styles["metricSubtext"]}>
                in progress & review
              </span>
            </div>

            <div
              className={styles["metricCard"]}
              data-testid="backlog-handoff-count"
            >
              <span className={styles["metricLabel"]}>Human Handoff</span>
              <span className={styles["metricValue"]}>
                {queueIssues !== null ? formatInteger(humanHandoffCount) : "—"}
              </span>
              <span className={styles["metricSubtext"]}>
                merge wait & escalated
              </span>
            </div>

            <div
              className={cx(
                styles["metricCard"],
                totalAnomalies > 0 && styles["metricCardAlert"],
              )}
              data-testid="backlog-anomalies-total"
            >
              <span className={styles["metricLabel"]}>Backlog Anomalies</span>
              <span className={styles["metricValue"]}>
                {summary !== null ? formatInteger(totalAnomalies) : "—"}
              </span>
              <span className={styles["metricSubtext"]}>
                malformed & prereq
              </span>
            </div>

            <div
              className={styles["metricCard"]}
              data-testid="backlog-lock-contention"
            >
              <span className={styles["metricLabel"]}>Lock Contention</span>
              <span className={styles["metricValue"]}>
                {locksHealth !== null
                  ? formatPercent(locksHealth.contention_rate)
                  : "—"}
              </span>
              <span className={styles["metricSubtext"]}>
                {locksHealth !== null
                  ? `${formatInteger(locksHealth.contention_events)} events`
                  : "—"}
              </span>
            </div>
          </section>

          <div className={styles["twoColumnGrid"]}>
            <Panel
              title={
                isAllReposMode
                  ? "Active CONWIP by Repository"
                  : "Repository CONWIP Summary"
              }
              subtitle="Derived from /v1/fleet/agents active slots and active /v1/issues rows"
              actions={
                <span className={styles["countBadge"]}>
                  {`${formatInteger(repoConwipRows.length)} ${repoConwipRows.length === 1 ? "repo" : "repos"}`}
                </span>
              }
              flush
            >
              {fleetError !== null && fleetAgents === null ? (
                <div className={styles["errorBannerWrap"]}>
                  <StateNotice
                    kind="error"
                    title="Unable to load fleet slot data"
                    description={fleetError}
                    onRetry={handleRetry}
                  />
                </div>
              ) : repoConwipRows.length === 0 ? (
                <div className={styles["errorBannerWrap"]}>
                  <StateNotice
                    kind="empty"
                    title="No active repository CONWIP data"
                    description="No active fleet agents or in-flight issues were recorded for the selected scope and time window."
                  />
                </div>
              ) : (
                <>
                  <DataTable caption="Active CONWIP counts grouped by repository">
                    <thead>
                      <tr>
                        <th scope="col">Repository</th>
                        <th scope="col" className={dataTableClasses.numeric}>
                          Active Slots
                        </th>
                        <th scope="col" className={dataTableClasses.numeric}>
                          In Flight
                        </th>
                        <th scope="col" className={dataTableClasses.numeric}>
                          Human Handoff
                        </th>
                        <th scope="col" className={dataTableClasses.numeric}>
                          Agents Active
                        </th>
                      </tr>
                    </thead>
                    <tbody>
                      {repoConwipRows.map((row) => (
                        <tr key={row.repo}>
                          <td>
                            <div className={styles["repoCell"]}>
                              <RepoBadge repo={row.repo} />
                              <ExternalGitHubLink
                                target={{ kind: "repo", repo: row.repo }}
                                className={cx(styles["externalHint"])}
                              >
                                GitHub
                              </ExternalGitHubLink>
                            </div>
                          </td>
                          <td className={dataTableClasses.numeric}>
                            {formatInteger(row.activeAgentSlots)}
                          </td>
                          <td className={dataTableClasses.numeric}>
                            {formatInteger(row.inFlightIssues)}
                          </td>
                          <td className={dataTableClasses.numeric}>
                            {formatInteger(row.humanHandoffIssues)}
                          </td>
                          <td className={dataTableClasses.numeric}>
                            {`${formatInteger(row.activeAgents)} / ${formatInteger(row.totalAgents)}`}
                          </td>
                        </tr>
                      ))}
                    </tbody>
                  </DataTable>
                  <p className={styles["scopeNote"]}>
                    Displays active counts only; configured per-repository caps
                    (limits.max_active_backlog_items) are not exposed in Phase 1
                    telemetry DTOs.
                  </p>
                </>
              )}
            </Panel>

            <Panel
              title="Per-Agent Active Slots"
              subtitle="Live active issue slot allocation per agent from /v1/fleet/agents"
              actions={
                <span className={styles["countBadge"]}>
                  {`${formatInteger(agentSlots.length)} ${agentSlots.length === 1 ? "agent" : "agents"}`}
                </span>
              }
              flush
            >
              {fleetError !== null && fleetAgents === null ? (
                <div className={styles["errorBannerWrap"]}>
                  <StateNotice
                    kind="error"
                    title="Unable to load per-agent slots"
                    description={fleetError}
                    onRetry={handleRetry}
                  />
                </div>
              ) : agentSlots.length === 0 ? (
                <div className={styles["errorBannerWrap"]}>
                  <StateNotice
                    kind="empty"
                    title="No agents reporting"
                    description="No fleet agent heartbeats are visible in the selected repository scope."
                  />
                </div>
              ) : (
                <DataTable caption="Per-agent active slot breakdown">
                  <thead>
                    <tr>
                      <th scope="col">Agent</th>
                      <th scope="col">Status</th>
                      <th scope="col" className={dataTableClasses.numeric}>
                        Active Slots
                      </th>
                      {isAllReposMode ? (
                        <th scope="col">Repositories</th>
                      ) : null}
                      <th scope="col">Current Work</th>
                    </tr>
                  </thead>
                  <tbody>
                    {agentSlots.map((slot) => (
                      <tr key={slot.agent}>
                        <td>
                          <Link
                            to={buildAgentPath(slot.agent, searchParams)}
                            className={styles["agentLink"]}
                          >
                            {slot.agent}
                          </Link>
                        </td>
                        <td>
                          <StatusPill status={slot.overallStatus} />
                        </td>
                        <td className={dataTableClasses.numeric}>
                          {formatInteger(slot.activeSlots)}
                        </td>
                        {isAllReposMode ? (
                          <td>
                            <div className={styles["repoList"]}>
                              {slot.repos.map((repo) => (
                                <RepoBadge key={repo} repo={repo} />
                              ))}
                            </div>
                          </td>
                        ) : null}
                        <td>
                          {slot.activeItems.length === 0 ? (
                            <span className={styles["muted"]}>—</span>
                          ) : (
                            <div className={styles["workList"]}>
                              {slot.activeItems.map((item, idx) => (
                                <span
                                  key={`${item.repo}-${item.issueNumber ?? "none"}-${item.prNumber ?? "none"}-${idx}`}
                                >
                                  {item.issueNumber !== null &&
                                  isPositiveInteger(item.issueNumber) ? (
                                    <Link
                                      to={buildIssuePath(
                                        item.issueNumber,
                                        item.repo,
                                      )}
                                      className={styles["issueLink"]}
                                    >
                                      {`#${item.issueNumber}`}
                                    </Link>
                                  ) : item.prNumber !== null &&
                                    isPositiveInteger(item.prNumber) ? (
                                    <ExternalGitHubLink
                                      target={{
                                        kind: "pr",
                                        repo: item.repo,
                                        number: item.prNumber,
                                      }}
                                    />
                                  ) : (
                                    <span className={styles["muted"]}>—</span>
                                  )}
                                </span>
                              ))}
                            </div>
                          )}
                        </td>
                      </tr>
                    ))}
                  </tbody>
                </DataTable>
              )}
            </Panel>
          </div>

          <Panel
            title="In-Flight & Human-Handoff Queue"
            subtitle="Active work items (in progress, awaiting review) and human-handoff items (awaiting human merge, escalated)"
            actions={
              <span className={styles["countBadge"]}>
                {`${formatInteger(safeQueueIssues.length)} ${safeQueueIssues.length === 1 ? "item" : "items"}`}
              </span>
            }
            flush
          >
            {issuesError !== null && queueIssues === null ? (
              <div className={styles["errorBannerWrap"]}>
                <StateNotice
                  kind="error"
                  title="Unable to load in-flight issue queue"
                  description={issuesError}
                  onRetry={handleRetry}
                />
              </div>
            ) : (
              <>
                {issuesError !== null ? (
                  <div className={styles["errorBannerWrap"]}>
                    <StateNotice
                      kind="error"
                      title="Partial issue queue refresh error"
                      description={issuesError}
                      onRetry={handleRetry}
                    />
                  </div>
                ) : null}

                {safeQueueIssues.length === 0 ? (
                  <div className={styles["errorBannerWrap"]}>
                    <StateNotice
                      kind="empty"
                      title="Queue is clear"
                      description="No in-progress, awaiting-review, awaiting-human-merge, or escalated issues match the current scope and time window."
                    />
                  </div>
                ) : (
                  <DataTable caption="In-flight and human-handoff issue queue">
                    <thead>
                      <tr>
                        <th scope="col">Issue</th>
                        {isAllReposMode ? (
                          <th scope="col">Repository</th>
                        ) : null}
                        <th scope="col">Status</th>
                        <th scope="col">Elapsed Wait</th>
                        <th scope="col">Owner</th>
                        <th scope="col">PR</th>
                      </tr>
                    </thead>
                    <tbody>
                      {safeQueueIssues.map((issue) => {
                        const waitInfo = computeIssueWaitInfo(
                          issue,
                          snapshotNowMs,
                        );
                        const statusBadgeClass = isBacklogQueueStatus(
                          issue.status,
                        )
                          ? QUEUE_STATUS_BADGE_CLASSES[issue.status]
                          : undefined;
                        const ownerAgent = issue.owner_agent ?? null;
                        const prNumber = issue.pr_number ?? null;

                        return (
                          <tr
                            key={
                              issue.issue_trace_id.length > 0
                                ? issue.issue_trace_id
                                : `${issue.repo}#${issue.issue_number}`
                            }
                          >
                            <td>
                              <Link
                                to={buildIssuePath(
                                  issue.issue_number,
                                  issue.repo,
                                )}
                                className={styles["issueLink"]}
                              >
                                {`#${issue.issue_number}`}
                              </Link>{" "}
                              <ExternalGitHubLink
                                target={{
                                  kind: "issue",
                                  repo: issue.repo,
                                  number: issue.issue_number,
                                }}
                                className={cx(styles["externalHint"])}
                              >
                                GitHub
                              </ExternalGitHubLink>
                            </td>
                            {isAllReposMode ? (
                              <td>
                                <RepoBadge repo={issue.repo} />
                              </td>
                            ) : null}
                            <td>
                              <span
                                className={cx(
                                  styles["statusBadge"],
                                  statusBadgeClass,
                                )}
                              >
                                {formatIssueLifecycleStatus(issue.status)}
                              </span>
                              {issue.escalation_count > 0 ? (
                                <span
                                  className={styles["escalationChip"]}
                                  title={`${issue.escalation_count} escalation(s)`}
                                >
                                  {`${issue.escalation_count} esc`}
                                </span>
                              ) : null}
                            </td>
                            <td
                              title={
                                waitInfo.anchorIso !== null
                                  ? formatCompactUtc(waitInfo.anchorIso)
                                  : undefined
                              }
                            >
                              <span className={styles["waitDuration"]}>
                                {formatWaitDuration(waitInfo.waitMs)}
                              </span>
                              <span className={styles["waitLabel"]}>
                                {waitInfo.label}
                              </span>
                            </td>
                            <td>
                              {ownerAgent !== null && ownerAgent.length > 0 ? (
                                <Link
                                  to={buildAgentPath(ownerAgent, searchParams)}
                                  className={styles["agentLink"]}
                                >
                                  {ownerAgent}
                                </Link>
                              ) : (
                                <span className={styles["muted"]}>
                                  Unassigned
                                </span>
                              )}
                            </td>
                            <td>
                              {prNumber !== null &&
                              isPositiveInteger(prNumber) ? (
                                <ExternalGitHubLink
                                  target={{
                                    kind: "pr",
                                    repo: issue.repo,
                                    number: prNumber,
                                  }}
                                />
                              ) : (
                                <span className={styles["muted"]}>—</span>
                              )}
                            </td>
                          </tr>
                        );
                      })}
                    </tbody>
                  </DataTable>
                )}
              </>
            )}
          </Panel>

          <Panel
            title="Backlog Integrity & Lock Health"
            subtitle="Parser anomaly signals from /v1/kpis/summary and atomic refs/fabrica/locks/backlog metrics from /v1/locks/health"
            actions={
              <span className={styles["countBadge"]}>
                {filters.repo !== null
                  ? `Repo: ${filters.repo}`
                  : "All repositories"}
              </span>
            }
          >
            <div className={styles["sectionStack"]}>
              <div>
                <h3 className={styles["subheading"]}>
                  Backlog Integrity Diagnostics
                </h3>
                {summaryError !== null && summary === null ? (
                  <StateNotice
                    kind="error"
                    title="Unable to load backlog integrity diagnostics"
                    description={summaryError}
                    onRetry={handleRetry}
                  />
                ) : summary !== null ? (
                  <div className={styles["anomalyGrid"]}>
                    <div
                      className={cx(
                        styles["anomalyCard"],
                        summary.backlog_row_malformed_count > 0 &&
                          styles["anomalyCardWarning"],
                      )}
                      data-testid="backlog-row-malformed-count"
                    >
                      <div className={styles["anomalyHeader"]}>
                        <span className={styles["anomalyLabel"]}>
                          Malformed Backlog Rows
                        </span>
                        <span className={styles["anomalyCode"]}>
                          backlog.row_malformed
                        </span>
                      </div>
                      <span className={styles["anomalyValue"]}>
                        {formatInteger(summary.backlog_row_malformed_count)}
                      </span>
                    </div>

                    <div
                      className={cx(
                        styles["anomalyCard"],
                        summary.backlog_prerequisite_anomaly_count > 0 &&
                          styles["anomalyCardWarning"],
                      )}
                      data-testid="backlog-prerequisite-anomaly-count"
                    >
                      <div className={styles["anomalyHeader"]}>
                        <span className={styles["anomalyLabel"]}>
                          Prerequisite Anomalies
                        </span>
                        <span className={styles["anomalyCode"]}>
                          backlog.prerequisite_anomaly
                        </span>
                      </div>
                      <span className={styles["anomalyValue"]}>
                        {formatInteger(
                          summary.backlog_prerequisite_anomaly_count,
                        )}
                      </span>
                    </div>
                  </div>
                ) : null}
              </div>

              <div>
                <h3 className={styles["subheading"]}>Lock Health Metrics</h3>
                {locksError !== null && locksHealth === null ? (
                  <StateNotice
                    kind="error"
                    title="Unable to load lock health"
                    description={locksError}
                    onRetry={handleRetry}
                  />
                ) : locksHealth !== null ? (
                  <div className={styles["sectionStack"]}>
                    {locksError !== null ? (
                      <StateNotice
                        kind="error"
                        title="Lock health refresh failed"
                        description={locksError}
                        onRetry={handleRetry}
                      />
                    ) : null}

                    <div className={styles["lockStatsGrid"]}>
                      <div className={styles["lockStatCard"]}>
                        <span className={styles["lockStatLabel"]}>
                          Acquisitions
                        </span>
                        <span className={styles["lockStatValue"]}>
                          {formatInteger(locksHealth.acquisitions)}
                        </span>
                      </div>
                      <div className={styles["lockStatCard"]}>
                        <span className={styles["lockStatLabel"]}>
                          Contention rate
                        </span>
                        <span className={styles["lockStatValue"]}>
                          {formatPercent(locksHealth.contention_rate)}
                        </span>
                      </div>
                      <div className={styles["lockStatCard"]}>
                        <span className={styles["lockStatLabel"]}>
                          Contention events
                        </span>
                        <span className={styles["lockStatValue"]}>
                          {formatInteger(locksHealth.contention_events)}
                        </span>
                      </div>
                      <div className={styles["lockStatCard"]}>
                        <span className={styles["lockStatLabel"]}>
                          Stale locks deleted
                        </span>
                        <span className={styles["lockStatValue"]}>
                          {formatInteger(locksHealth.stale_locks_deleted)}
                        </span>
                      </div>
                      <div className={styles["lockStatCard"]}>
                        <span className={styles["lockStatLabel"]}>
                          Acquire exhausted
                        </span>
                        <span className={styles["lockStatValue"]}>
                          {formatInteger(locksHealth.acquire_exhausted_count)}
                        </span>
                      </div>
                      <div className={styles["lockStatCard"]}>
                        <span className={styles["lockStatLabel"]}>
                          Conflict retries
                        </span>
                        <span className={styles["lockStatValue"]}>
                          {formatInteger(locksHealth.conflict_retries)}
                        </span>
                      </div>
                    </div>

                    <DataTable caption="Backlog lock wait and hold duration percentiles">
                      <thead>
                        <tr>
                          <th scope="col">Lock phase</th>
                          <th scope="col" className={dataTableClasses.numeric}>
                            Samples
                          </th>
                          <th scope="col" className={dataTableClasses.numeric}>
                            p50
                          </th>
                          <th scope="col" className={dataTableClasses.numeric}>
                            p90
                          </th>
                          <th scope="col" className={dataTableClasses.numeric}>
                            p95
                          </th>
                        </tr>
                      </thead>
                      <tbody>
                        <tr>
                          <td>Lock wait (lock_wait_ms)</td>
                          <td className={dataTableClasses.numeric}>
                            {formatInteger(locksHealth.lock_wait_ms.count)}
                          </td>
                          <td className={dataTableClasses.numeric}>
                            {formatDurationMs(locksHealth.lock_wait_ms.p50_ms)}
                          </td>
                          <td className={dataTableClasses.numeric}>
                            {formatDurationMs(locksHealth.lock_wait_ms.p90_ms)}
                          </td>
                          <td className={dataTableClasses.numeric}>
                            {formatDurationMs(locksHealth.lock_wait_ms.p95_ms)}
                          </td>
                        </tr>
                        <tr>
                          <td>Lock hold (lock_hold_ms)</td>
                          <td className={dataTableClasses.numeric}>
                            {formatInteger(locksHealth.lock_hold_ms.count)}
                          </td>
                          <td className={dataTableClasses.numeric}>
                            {formatDurationMs(locksHealth.lock_hold_ms.p50_ms)}
                          </td>
                          <td className={dataTableClasses.numeric}>
                            {formatDurationMs(locksHealth.lock_hold_ms.p90_ms)}
                          </td>
                          <td className={dataTableClasses.numeric}>
                            {formatDurationMs(locksHealth.lock_hold_ms.p95_ms)}
                          </td>
                        </tr>
                      </tbody>
                    </DataTable>
                  </div>
                ) : null}
              </div>

              <div
                className={styles["remediationBox"]}
                data-testid="backlog-remediation-guidance"
              >
                <h3 className={styles["remediationTitle"]}>
                  Manual Remediation (Read-Only Dashboard)
                </h3>
                <p className={styles["remediationText"]}>
                  This dashboard is strictly read-only and exposes no backlog or
                  lock mutation controls. To fix malformed rows, resolve
                  prerequisite anomalies, or inspect/release stale leases, edit
                  the central Backlog Issue directly in{" "}
                  {filters.repo !== null ? (
                    <ExternalGitHubLink
                      target={{ kind: "repo", repo: filters.repo }}
                    >
                      GitHub Issues
                    </ExternalGitHubLink>
                  ) : (
                    <span>GitHub Issues</span>
                  )}{" "}
                  and coordinate lock operations via{" "}
                  <code className={styles["inlineCode"]}>
                    ./tools/backlog-lock
                  </code>{" "}
                  (for example{" "}
                  <code className={styles["inlineCode"]}>
                    ./tools/backlog-lock status
                  </code>
                  ).
                </p>
              </div>
            </div>
          </Panel>
        </>
      )}
    </div>
  );
}
