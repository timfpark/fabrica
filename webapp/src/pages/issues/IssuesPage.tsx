import {
  useCallback,
  useEffect,
  useId,
  useMemo,
  useRef,
  useState,
} from "react";
import { Link, useSearchParams } from "react-router";
import { apiClient } from "../../api/client";
import type { components, paths } from "../../api/client";
import {
  SSE_EVENT_LIFECYCLE_UPDATED,
  SSE_EVENT_TELEMETRY_EVENT,
} from "../../api/stream";
import {
  DataTable,
  dataTableClasses,
  ExternalGitHubLink,
  Panel,
  RepoBadge,
  StateNotice,
} from "../../components";
import { cx } from "../../lib/cx";
import type { TimeBounds } from "../../lib/filters";
import { formatDurationMs, formatRelativeTime } from "../../lib/format";
import { isPositiveInteger } from "../../lib/githubLinks";
import { buildAgentPath, buildIssuePath } from "../../lib/routes";
import { useShell } from "../../shell/ShellContext";
import { formatAiCredits } from "../agents/agentHelpers";
import {
  AGENT_ROLE_OPTIONS,
  ALL_ISSUE_STATUSES_PARAM,
  appendPaginatedIssues,
  DEFAULT_ISSUE_STATUS_FILTER,
  DEFAULT_ISSUES_LIMIT,
  formatIssueLifecycleStatus,
  formatIssuesEmptyDescription,
  formatIssueStatusFilterLabel,
  getEffectiveIssueRecency,
  getIssueRecencyColumnHeader,
  IN_FLIGHT_ISSUE_STATUS_PARAM,
  isAgentRoleFilter,
  isBuiltInIssueStatusFilter,
  ISSUE_STATUS_OPTIONS,
  parseIssueStatusList,
  resolveIssueStatusFilter,
  serializeIssueStatusList,
  updateVisibleIssueSummary,
} from "./issueHelpers";
import type {
  AgentRoleFilter,
  IssueLifecycleStatus,
  IssueLifecycleSummary,
  IssuesListResponse,
} from "./issueHelpers";
import styles from "./IssuesPage.module.css";

interface IssuesFetchResult {
  readonly data: IssuesListResponse | null;
  readonly notFound: boolean;
  readonly errorMessage: string | null;
}

interface IssuesPageState {
  readonly key: string;
  readonly snapshotSeq: number;
  readonly issues: ReadonlyArray<IssueLifecycleSummary>;
  readonly nextCursor: string | null;
  readonly snapshotBounds: TimeBounds | null;
  readonly isLoadingMore: boolean;
  readonly errorMessage: string | null;
  readonly loadMoreError: string | null;
}

const EMPTY_ISSUES: ReadonlyArray<IssueLifecycleSummary> = [];
const ESCALATION_EVENTS = new Set([
  "escalation.triggered",
  "issue.completed",
  "issue.completed_reconciled",
  "pr.merged",
  "pr.merged_reconciled",
]);

function issuesErrorState(
  key: string,
  errorMessage: string | null,
): IssuesPageState {
  return {
    key,
    snapshotSeq: 0,
    issues: EMPTY_ISSUES,
    nextCursor: null,
    snapshotBounds: null,
    isLoadingMore: false,
    errorMessage,
    loadMoreError: null,
  };
}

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

async function fetchIssuesPage(params: {
  readonly repo: string | null;
  readonly status: string | null;
  readonly escalation: components["schemas"]["IssueEscalationFilter"] | null;
  readonly agent: string | null;
  readonly role: AgentRoleFilter;
  readonly from: string;
  readonly to: string;
  readonly cursor: string | null;
}): Promise<IssuesFetchResult> {
  const query: NonNullable<paths["/v1/issues"]["get"]["parameters"]["query"]> =
    {
      from: params.from,
      to: params.to,
      limit: DEFAULT_ISSUES_LIMIT,
    };

  if (params.repo !== null) {
    query.repo = params.repo;
  }
  if (params.status !== null) {
    query.status = params.status;
  }
  if (params.escalation !== null) {
    query.escalation = params.escalation;
  }
  if (params.agent !== null) {
    query.agent = params.agent;
  }
  if (params.role !== "any") {
    query.role = params.role;
  }
  if (params.cursor !== null && params.cursor.length > 0) {
    query.cursor = params.cursor;
  }

  try {
    const result = await apiClient.GET("/v1/issues", {
      params: { query },
    });
    if (result.data !== undefined) {
      return { data: result.data, notFound: false, errorMessage: null };
    }
    return {
      data: null,
      notFound: result.response.status === 404,
      errorMessage: `Unable to load issues (HTTP ${result.response.status})`,
    };
  } catch {
    return {
      data: null,
      notFound: false,
      errorMessage: "Unable to reach /v1/issues telemetry endpoint",
    };
  }
}

export function IssuesPage() {
  const {
    filters,
    searchParams,
    setRepo,
    getTimeBounds,
    telemetry,
    subscribeToStream,
    subscribeToRefresh,
  } = useShell();
  const [, setSearchParams] = useSearchParams();

  const statusSelectId = useId();
  const roleSelectId = useId();
  const escalationSelectId = useId();

  const escalationFilter =
    searchParams.get("escalation") === "outstanding" ? "outstanding" : null;
  const rawStatus = searchParams.get("status");
  // The usual implicit Merged scope would hide outstanding work.
  const statusFilter =
    escalationFilter !== null && rawStatus === null
      ? null
      : resolveIssueStatusFilter(rawStatus);

  const rawRole = searchParams.get("role");
  const roleFilter: AgentRoleFilter = isAgentRoleFilter(rawRole)
    ? rawRole
    : "any";

  const currentScopeKey = useMemo(
    () =>
      JSON.stringify([
        filters.repo,
        statusFilter,
        escalationFilter,
        filters.agent,
        roleFilter,
        filters.window,
        filters.from,
        filters.to,
      ]),
    [
      filters.repo,
      statusFilter,
      escalationFilter,
      filters.agent,
      roleFilter,
      filters.window,
      filters.from,
      filters.to,
    ],
  );

  const [pageState, setPageState] = useState<IssuesPageState | null>(null);

  const isCurrentLoaded = pageState?.key === currentScopeKey;
  const activeSnapshotSeq = isCurrentLoaded ? pageState.snapshotSeq : 0;
  const activeIssues = isCurrentLoaded ? pageState.issues : EMPTY_ISSUES;
  const activeNextCursor = isCurrentLoaded ? pageState.nextCursor : null;
  const activeSnapshotBounds = isCurrentLoaded
    ? pageState.snapshotBounds
    : null;
  const activeIsLoadingMore = isCurrentLoaded ? pageState.isLoadingMore : false;
  const activeErrorMessage = isCurrentLoaded ? pageState.errorMessage : null;
  const activeLoadMoreError = isCurrentLoaded ? pageState.loadMoreError : null;
  const isLoading = !isCurrentLoaded;

  const activeRef = useRef<boolean>(true);
  const currentScopeKeyRef = useRef<string>(currentScopeKey);
  const requestSeqRef = useRef<number>(0);
  const appliedSnapshotSeqRef = useRef<number>(0);
  const loadMoreSeqRef = useRef<number>(0);
  const outstandingTimerRef = useRef<number | undefined>(undefined);
  const outstandingRequestRef = useRef<{ pending: boolean } | null>(null);

  const applyFirstPage = useCallback(
    (
      requestSeq: number,
      targetKey: string,
      bounds: TimeBounds,
      result: IssuesFetchResult,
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
      setPageState((prev) => {
        if (data !== null && nextSnapshotSeq !== null) {
          return {
            key: targetKey,
            snapshotSeq: nextSnapshotSeq,
            issues: data.issues,
            nextCursor: data.next_cursor ?? null,
            snapshotBounds: bounds,
            isLoadingMore: false,
            errorMessage: null,
            loadMoreError: null,
          };
        }
        if (!result.notFound && prev?.key === targetKey) {
          return { ...prev, errorMessage };
        }
        return issuesErrorState(targetKey, errorMessage);
      });
    },
    [],
  );

  const loadFirstPage = useCallback((): Promise<void> => {
    const requestSeq = requestSeqRef.current + 1;
    requestSeqRef.current = requestSeq;
    const targetKey = currentScopeKey;
    const bounds = getTimeBounds();
    return fetchIssuesPage({
      repo: filters.repo,
      status: statusFilter,
      escalation: escalationFilter,
      agent: filters.agent,
      role: roleFilter,
      from: bounds.from,
      to: bounds.to,
      cursor: null,
    }).then((result) => {
      applyFirstPage(requestSeq, targetKey, bounds, result);
    });
  }, [
    currentScopeKey,
    filters.repo,
    statusFilter,
    escalationFilter,
    filters.agent,
    roleFilter,
    getTimeBounds,
    applyFirstPage,
  ]);

  const loadIssues = useCallback(async (): Promise<void> => {
    if (escalationFilter === null) {
      return loadFirstPage();
    }

    // A shell refresh or retry also covers any burst still in its 250 ms window.
    window.clearTimeout(outstandingTimerRef.current);
    outstandingTimerRef.current = undefined;
    if (outstandingRequestRef.current !== null) {
      outstandingRequestRef.current.pending = true;
      return;
    }

    const request = { pending: false };
    outstandingRequestRef.current = request;
    do {
      request.pending = false;
      await loadFirstPage();
      if (outstandingRequestRef.current !== request) {
        return;
      }
    } while (request.pending);
    outstandingRequestRef.current = null;
  }, [escalationFilter, loadFirstPage]);

  useEffect(() => {
    activeRef.current = true;
    currentScopeKeyRef.current = currentScopeKey;
    void loadIssues();
    return () => {
      activeRef.current = false;
      requestSeqRef.current += 1;
      appliedSnapshotSeqRef.current += 1;
      outstandingRequestRef.current = null;
      window.clearTimeout(outstandingTimerRef.current);
      outstandingTimerRef.current = undefined;
    };
  }, [currentScopeKey, loadIssues]);

  useEffect(() => {
    return subscribeToRefresh((reason) => {
      if (reason === "initial" || reason === "scope_change") {
        return;
      }
      void loadIssues();
    });
  }, [subscribeToRefresh, loadIssues]);

  useEffect(() => {
    if (escalationFilter !== null) {
      // Neither an individual trigger nor a lifecycle frame proves membership.
      // Coalesce bursts and re-query even for issues outside the visible page.
      return subscribeToStream((frame) => {
        const repo =
          frame.type === SSE_EVENT_LIFECYCLE_UPDATED
            ? frame.data.lifecycle.repo
            : frame.type === SSE_EVENT_TELEMETRY_EVENT &&
                ESCALATION_EVENTS.has(frame.data.record.event)
              ? frame.data.record.repo
              : null;
        if (
          repo === null ||
          (filters.repo !== null && repo !== filters.repo) ||
          outstandingTimerRef.current !== undefined ||
          outstandingRequestRef.current?.pending
        ) {
          return;
        }
        outstandingTimerRef.current = window.setTimeout(() => {
          void loadIssues();
        }, 250);
      });
    }
    const targetKey = currentScopeKey;
    return subscribeToStream((frame) => {
      if (frame.type !== SSE_EVENT_LIFECYCLE_UPDATED) {
        return;
      }
      const updated = frame.data.lifecycle;
      if (filters.repo !== null && updated.repo !== filters.repo) {
        return;
      }
      setPageState((prev) => {
        if (prev === null || prev.key !== targetKey) {
          return prev;
        }
        const nextIssues = updateVisibleIssueSummary(prev.issues, updated);
        if (nextIssues === prev.issues) {
          return prev;
        }
        return {
          ...prev,
          issues: nextIssues,
        };
      });
    });
  }, [
    subscribeToStream,
    filters.repo,
    currentScopeKey,
    escalationFilter,
    loadIssues,
  ]);

  const handleStatusChange = useCallback(
    (nextValue: string): void => {
      setSearchParams(
        (prev) => {
          const next = new URLSearchParams(prev);
          if (nextValue === ALL_ISSUE_STATUSES_PARAM || nextValue === "") {
            next.set("status", ALL_ISSUE_STATUSES_PARAM);
            return next;
          }
          const parsed = parseIssueStatusList(nextValue);
          if (parsed === null) {
            next.delete("status");
            return next;
          }
          const normalized = serializeIssueStatusList(parsed);
          if (
            normalized === DEFAULT_ISSUE_STATUS_FILTER &&
            escalationFilter === null
          ) {
            next.delete("status");
          } else {
            next.set("status", normalized);
          }
          return next;
        },
        { replace: false },
      );
    },
    [setSearchParams, escalationFilter],
  );

  const handleEscalationChange = (value: string): void => {
    setSearchParams((prev) => {
      const next = new URLSearchParams(prev);
      if (value === "outstanding") {
        next.set("escalation", value);
      } else {
        next.delete("escalation");
      }
      return next;
    });
  };

  const handleRoleChange = useCallback(
    (nextValue: string): void => {
      setSearchParams(
        (prev) => {
          const next = new URLSearchParams(prev);
          if (isAgentRoleFilter(nextValue) && nextValue !== "any") {
            next.set("role", nextValue);
          } else {
            next.delete("role");
          }
          return next;
        },
        { replace: false },
      );
    },
    [setSearchParams],
  );

  const handleResetLocalFilters = useCallback((): void => {
    setSearchParams(
      (prev) => {
        const next = new URLSearchParams(prev);
        next.delete("status");
        next.delete("role");
        next.delete("escalation");
        return next;
      },
      { replace: false },
    );
  }, [setSearchParams]);

  const handleShowAllStatuses = useCallback((): void => {
    handleStatusChange(ALL_ISSUE_STATUSES_PARAM);
  }, [handleStatusChange]);

  const handleLoadMore = useCallback((): void => {
    if (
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

    setPageState((prev) =>
      prev !== null &&
      prev.key === targetKey &&
      prev.snapshotSeq === snapshotSeq
        ? { ...prev, isLoadingMore: true, loadMoreError: null }
        : prev,
    );

    void fetchIssuesPage({
      repo: filters.repo,
      status: statusFilter,
      escalation: escalationFilter,
      agent: filters.agent,
      role: roleFilter,
      from: bounds.from,
      to: bounds.to,
      cursor,
    }).then((result) => {
      if (
        !activeRef.current ||
        currentScopeKeyRef.current !== targetKey ||
        appliedSnapshotSeqRef.current !== snapshotSeq
      ) {
        return;
      }
      const isLatestLoadMore = loadMoreSeqRef.current === loadMoreSeq;
      const { data, errorMessage } = result;
      setPageState((prev) => {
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
            issues: appendPaginatedIssues(prev.issues, data.issues),
            nextCursor: data.next_cursor ?? null,
            loadMoreError: null,
            isLoadingMore: isLatestLoadMore ? false : prev.isLoadingMore,
          };
        }
        if (result.notFound) {
          return issuesErrorState(targetKey, errorMessage);
        }
        return {
          ...prev,
          loadMoreError: errorMessage ?? "Unable to load more issue lifecycles",
          isLoadingMore: isLatestLoadMore ? false : prev.isLoadingMore,
        };
      });
    });
  }, [
    isCurrentLoaded,
    activeSnapshotSeq,
    activeNextCursor,
    activeIsLoadingMore,
    currentScopeKey,
    activeSnapshotBounds,
    filters.repo,
    statusFilter,
    escalationFilter,
    filters.agent,
    roleFilter,
    getTimeBounds,
  ]);

  const handleRetry = useCallback(() => {
    setPageState((prev) =>
      prev !== null && prev.key === currentScopeKey && prev.issues.length > 0
        ? { ...prev, errorMessage: null }
        : null,
    );
    void loadIssues();
    void telemetry.refresh();
  }, [currentScopeKey, loadIssues, telemetry]);

  const showRepoColumn = filters.repo === null;
  const hasLocalFilters =
    statusFilter !== DEFAULT_ISSUE_STATUS_FILTER ||
    roleFilter !== "any" ||
    escalationFilter !== null;
  const isCustomMultiStatus =
    statusFilter !== null && !isBuiltInIssueStatusFilter(statusFilter);
  const recencyColumnHeader = getIssueRecencyColumnHeader(statusFilter);

  return (
    <div className={styles["page"]}>
      <header className={styles["header"]}>
        <div>
          <h1 className={styles["title"]}>Issues</h1>
          <p className={styles["description"]}>
            {filters.repo !== null
              ? `Tracked issue lifecycles and trace drill-downs for ${filters.repo}.`
              : "Tracked issue lifecycles across all repositories with status, agent, and role slicing."}
          </p>
        </div>
      </header>

      <section
        className={styles["filterBar"]}
        aria-label="Issue lifecycle filters"
      >
        <div className={styles["filterControl"]}>
          <label htmlFor={statusSelectId} className={styles["filterLabel"]}>
            Status
          </label>
          <select
            id={statusSelectId}
            aria-label="Lifecycle status"
            className={styles["filterSelect"]}
            value={statusFilter ?? ALL_ISSUE_STATUSES_PARAM}
            onChange={(event) => handleStatusChange(event.target.value)}
          >
            <option value={ALL_ISSUE_STATUSES_PARAM}>All statuses</option>
            <option value={IN_FLIGHT_ISSUE_STATUS_PARAM}>In Flight</option>
            {ISSUE_STATUS_OPTIONS.map((option) => (
              <option key={option.value} value={option.value}>
                {option.label}
              </option>
            ))}
            {isCustomMultiStatus ? (
              <option value={statusFilter}>
                {formatIssueStatusFilterLabel(statusFilter)}
              </option>
            ) : null}
          </select>
        </div>

        <div className={styles["filterControl"]}>
          <label htmlFor={roleSelectId} className={styles["filterLabel"]}>
            Role
          </label>
          <select
            id={roleSelectId}
            aria-label="Agent role"
            className={styles["filterSelect"]}
            value={roleFilter}
            onChange={(event) => handleRoleChange(event.target.value)}
          >
            {AGENT_ROLE_OPTIONS.map((option) => (
              <option key={option.value} value={option.value}>
                {option.label}
              </option>
            ))}
          </select>
        </div>

        <div className={styles["filterControl"]}>
          <label htmlFor={escalationSelectId} className={styles["filterLabel"]}>
            Escalation
          </label>
          <select
            id={escalationSelectId}
            className={styles["filterSelect"]}
            value={escalationFilter ?? ""}
            onChange={(event) => handleEscalationChange(event.target.value)}
          >
            <option value="">Any</option>
            <option value="outstanding">Outstanding</option>
          </select>
        </div>

        {hasLocalFilters ? (
          <button
            type="button"
            className={styles["clearButton"]}
            onClick={handleResetLocalFilters}
          >
            Clear filters
          </button>
        ) : null}
      </section>

      {isLoading ? (
        <StateNotice
          kind="loading"
          title="Loading issues"
          description="Fetching tracked issue lifecycles from /v1/issues."
        />
      ) : activeErrorMessage !== null && activeIssues.length === 0 ? (
        <StateNotice
          kind="error"
          title="Unable to load issues"
          description={activeErrorMessage}
          onRetry={handleRetry}
        />
      ) : activeIssues.length === 0 ? (
        <StateNotice
          kind="empty"
          title="No issues match this scope"
          description={
            escalationFilter !== null
              ? "No confirmed outstanding escalations match these filters. Try broadening the filters or time window."
              : formatIssuesEmptyDescription({
                  statusFilter,
                  roleFilter,
                  repo: filters.repo,
                  agent: filters.agent,
                })
          }
          {...(statusFilter !== null
            ? {
                onRetry: handleShowAllStatuses,
                retryLabel: "Show all statuses",
              }
            : {})}
        />
      ) : (
        <Panel
          title="Issue Lifecycles"
          subtitle="Select an issue to inspect its chronological runner + GitHub trace and stage breakdown"
          actions={
            <span className={styles["countBadge"]}>
              {`${activeIssues.length} ${activeIssues.length === 1 ? "issue" : "issues"}`}
            </span>
          }
          flush
        >
          {activeErrorMessage !== null ? (
            <div className={styles["errorBannerWrap"]}>
              <StateNotice
                kind="error"
                title="Issues refresh failed"
                description={activeErrorMessage}
                onRetry={handleRetry}
              />
            </div>
          ) : null}

          <DataTable caption="Tracked issue lifecycles">
            <thead>
              <tr>
                {showRepoColumn ? <th scope="col">Repository</th> : null}
                <th scope="col">Issue</th>
                <th scope="col">Status</th>
                <th scope="col">Owner</th>
                <th scope="col">PR</th>
                <th scope="col" className={dataTableClasses.numeric}>
                  Lead Time
                </th>
                <th scope="col" className={dataTableClasses.numeric}>
                  Cycle Time
                </th>
                <th scope="col" className={dataTableClasses.numeric}>
                  Rework
                </th>
                <th scope="col" className={dataTableClasses.numeric}>
                  AI Credits
                </th>
                <th scope="col">{recencyColumnHeader}</th>
              </tr>
            </thead>
            <tbody>
              {activeIssues.map((issue) => {
                const ownerAgent = issue.owner_agent ?? null;
                const prNumber = issue.pr_number ?? null;
                const hasValidPr =
                  prNumber !== null && isPositiveInteger(prNumber);
                const recency = getEffectiveIssueRecency(issue);
                return (
                  <tr
                    key={
                      issue.issue_trace_id.length > 0
                        ? issue.issue_trace_id
                        : `${issue.repo}#${issue.issue_number}`
                    }
                  >
                    {showRepoColumn ? (
                      <td>
                        <RepoBadge repo={issue.repo} onSelect={setRepo} />
                      </td>
                    ) : null}
                    <td>
                      <span className={styles["issueCell"]}>
                        <Link
                          to={buildIssuePath(issue.issue_number, issue.repo)}
                          className={styles["issueLink"]}
                        >
                          {`#${issue.issue_number}`}
                        </Link>
                        <ExternalGitHubLink
                          target={{
                            kind: "issue",
                            repo: issue.repo,
                            number: issue.issue_number,
                          }}
                          {...(styles["externalHint"] !== undefined
                            ? { className: styles["externalHint"] }
                            : {})}
                        >
                          GitHub
                        </ExternalGitHubLink>
                      </span>
                    </td>
                    <td>
                      <span
                        className={cx(
                          styles["statusBadge"],
                          STATUS_BADGE_CLASSES[issue.status],
                        )}
                      >
                        {formatIssueLifecycleStatus(issue.status)}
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
                        <span className={styles["muted"]}>—</span>
                      )}
                    </td>
                    <td>
                      {hasValidPr ? (
                        <ExternalGitHubLink
                          target={{
                            kind: "pr",
                            repo: issue.repo,
                            number: prNumber,
                          }}
                        >
                          {`#${prNumber}`}
                        </ExternalGitHubLink>
                      ) : (
                        <span className={styles["muted"]}>—</span>
                      )}
                    </td>
                    <td className={dataTableClasses.numeric}>
                      {formatDurationMs(issue.lead_time_ms)}
                    </td>
                    <td className={dataTableClasses.numeric}>
                      {formatDurationMs(issue.cycle_time_ms)}
                    </td>
                    <td className={dataTableClasses.numeric}>
                      <span
                        title={`${issue.review_rounds} review rounds, ${issue.rework_rounds} rework rounds, ${issue.escalation_count} escalations`}
                      >
                        {`${issue.rework_rounds}r`}
                      </span>
                      {issue.escalation_count > 0 ? (
                        <span className={styles["escalationChip"]}>
                          {`${issue.escalation_count} esc`}
                        </span>
                      ) : null}
                    </td>
                    <td className={dataTableClasses.numeric}>
                      {formatAiCredits(issue.total_ai_credits)}
                    </td>
                    <td>
                      <span className={styles["recencyCell"]}>
                        {recency.label !== recencyColumnHeader ? (
                          <span className={styles["recencyLabel"]}>
                            {recency.label}
                          </span>
                        ) : null}
                        <time
                          dateTime={recency.timestamp}
                          title={recency.tooltip}
                          className={styles["updatedTime"]}
                        >
                          {formatRelativeTime(recency.timestamp)}
                        </time>
                      </span>
                    </td>
                  </tr>
                );
              })}
            </tbody>
          </DataTable>

          {activeLoadMoreError !== null ? (
            <div className={styles["errorBannerWrap"]}>
              <StateNotice
                kind="error"
                title="Unable to load more issues"
                description={activeLoadMoreError}
                onRetry={handleLoadMore}
              />
            </div>
          ) : null}

          {activeNextCursor !== null && activeNextCursor.length > 0 ? (
            <div className={styles["paginationFooter"]}>
              <button
                type="button"
                className={styles["loadMoreButton"]}
                onClick={handleLoadMore}
                disabled={activeIsLoadingMore}
              >
                {activeIsLoadingMore
                  ? "Loading more issues…"
                  : "Load more issues"}
              </button>
            </div>
          ) : null}
        </Panel>
      )}
    </div>
  );
}
