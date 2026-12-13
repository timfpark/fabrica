import { useCallback, useEffect, useId, useRef, useState } from "react";
import { Link, useSearchParams } from "react-router";
import { apiClient } from "../../api/client";
import { SSE_EVENT_LIFECYCLE_UPDATED } from "../../api/stream";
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
import {
  formatCompactUtc,
  formatDurationMs,
  formatRelativeTime,
} from "../../lib/format";
import { isPositiveInteger } from "../../lib/githubLinks";
import { buildAgentPath, buildIssuePath } from "../../lib/routes";
import { useShell } from "../../shell/ShellContext";
import { formatAiCredits } from "../agents/agentHelpers";
import {
  AGENT_ROLE_OPTIONS,
  appendPaginatedIssues,
  DEFAULT_ISSUES_LIMIT,
  formatIssueLifecycleStatus,
  isAgentRoleFilter,
  isIssueLifecycleStatus,
  ISSUE_STATUS_OPTIONS,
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
  readonly errorMessage: string | null;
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
  readonly status: IssueLifecycleStatus | null;
  readonly agent: string | null;
  readonly role: AgentRoleFilter;
  readonly from: string;
  readonly to: string;
  readonly cursor: string | null;
}): Promise<IssuesFetchResult> {
  const query: {
    repo?: string;
    status?: IssueLifecycleStatus;
    agent?: string;
    role?: AgentRoleFilter;
    from?: string;
    to?: string;
    limit?: number;
    cursor?: string;
  } = {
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
      return { data: result.data, errorMessage: null };
    }
    return {
      data: null,
      errorMessage: `Unable to load issues (HTTP ${result.response.status})`,
    };
  } catch {
    return {
      data: null,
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

  const rawStatus = searchParams.get("status");
  const statusFilter: IssueLifecycleStatus | null = isIssueLifecycleStatus(
    rawStatus,
  )
    ? rawStatus
    : null;

  const rawRole = searchParams.get("role");
  const roleFilter: AgentRoleFilter = isAgentRoleFilter(rawRole)
    ? rawRole
    : "any";

  const [issues, setIssues] = useState<ReadonlyArray<IssueLifecycleSummary>>(
    [],
  );
  const [nextCursor, setNextCursor] = useState<string | null>(null);
  const [isLoading, setIsLoading] = useState<boolean>(true);
  const [isLoadingMore, setIsLoadingMore] = useState<boolean>(false);
  const [errorMessage, setErrorMessage] = useState<string | null>(null);
  const [loadMoreError, setLoadMoreError] = useState<string | null>(null);

  const activeRef = useRef<boolean>(true);
  const requestSeqRef = useRef<number>(0);
  const loadMoreSeqRef = useRef<number>(0);
  const snapshotBoundsRef = useRef<TimeBounds | null>(null);

  const applyFirstPage = useCallback(
    (
      requestSeq: number,
      bounds: TimeBounds,
      result: IssuesFetchResult,
    ): void => {
      if (!activeRef.current || requestSeqRef.current !== requestSeq) {
        return;
      }
      if (result.data !== null) {
        setIssues(result.data.issues);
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

  const loadIssues = useCallback((): Promise<void> => {
    const requestSeq = requestSeqRef.current + 1;
    requestSeqRef.current = requestSeq;
    const bounds = getTimeBounds();
    return fetchIssuesPage({
      repo: filters.repo,
      status: statusFilter,
      agent: filters.agent,
      role: roleFilter,
      from: bounds.from,
      to: bounds.to,
      cursor: null,
    }).then((result) => {
      applyFirstPage(requestSeq, bounds, result);
    });
  }, [
    filters.repo,
    statusFilter,
    filters.agent,
    roleFilter,
    getTimeBounds,
    applyFirstPage,
  ]);

  useEffect(() => {
    activeRef.current = true;
    void loadIssues();
    return () => {
      activeRef.current = false;
    };
  }, [loadIssues]);

  useEffect(() => {
    return subscribeToRefresh((reason) => {
      if (reason === "initial" || reason === "scope_change") {
        return;
      }
      void loadIssues();
    });
  }, [subscribeToRefresh, loadIssues]);

  useEffect(() => {
    return subscribeToStream((frame) => {
      if (frame.type !== SSE_EVENT_LIFECYCLE_UPDATED) {
        return;
      }
      const updated = frame.data.lifecycle;
      if (filters.repo !== null && updated.repo !== filters.repo) {
        return;
      }
      setIssues((previous) => updateVisibleIssueSummary(previous, updated));
    });
  }, [subscribeToStream, filters.repo]);

  const handleStatusChange = useCallback(
    (nextValue: string): void => {
      setSearchParams(
        (prev) => {
          const next = new URLSearchParams(prev);
          if (isIssueLifecycleStatus(nextValue)) {
            next.set("status", nextValue);
          } else {
            next.delete("status");
          }
          return next;
        },
        { replace: false },
      );
    },
    [setSearchParams],
  );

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
        return next;
      },
      { replace: false },
    );
  }, [setSearchParams]);

  const handleLoadMore = useCallback((): void => {
    if (nextCursor === null || nextCursor.length === 0 || isLoadingMore) {
      return;
    }
    const requestSeq = requestSeqRef.current;
    const loadMoreSeq = loadMoreSeqRef.current + 1;
    loadMoreSeqRef.current = loadMoreSeq;
    const bounds = snapshotBoundsRef.current ?? getTimeBounds();
    setIsLoadingMore(true);
    setLoadMoreError(null);

    void fetchIssuesPage({
      repo: filters.repo,
      status: statusFilter,
      agent: filters.agent,
      role: roleFilter,
      from: bounds.from,
      to: bounds.to,
      cursor: nextCursor,
    }).then((result) => {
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
        setIssues((previous) =>
          appendPaginatedIssues(previous, result.data!.issues),
        );
        setNextCursor(result.data.next_cursor ?? null);
        setLoadMoreError(null);
      } else {
        setLoadMoreError(
          result.errorMessage ?? "Unable to load more issue lifecycles",
        );
      }
      if (loadMoreSeqRef.current === loadMoreSeq) {
        setIsLoadingMore(false);
      }
    });
  }, [
    nextCursor,
    isLoadingMore,
    filters.repo,
    statusFilter,
    filters.agent,
    roleFilter,
    getTimeBounds,
  ]);

  const handleRetry = useCallback(() => {
    setIsLoading(true);
    void loadIssues();
    void telemetry.refresh();
  }, [loadIssues, telemetry]);

  const showRepoColumn = filters.repo === null;
  const hasLocalFilters = statusFilter !== null || roleFilter !== "any";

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
            value={statusFilter ?? ""}
            onChange={(event) => handleStatusChange(event.target.value)}
          >
            <option value="">All statuses</option>
            {ISSUE_STATUS_OPTIONS.map((option) => (
              <option key={option.value} value={option.value}>
                {option.label}
              </option>
            ))}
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

      {isLoading && issues.length === 0 ? (
        <StateNotice
          kind="loading"
          title="Loading issues"
          description="Fetching tracked issue lifecycles from /v1/issues."
        />
      ) : errorMessage !== null && issues.length === 0 ? (
        <StateNotice
          kind="error"
          title="Unable to load issues"
          description={errorMessage}
          onRetry={handleRetry}
        />
      ) : issues.length === 0 ? (
        <StateNotice
          kind="empty"
          title="No issues match this scope"
          description={
            hasLocalFilters || filters.repo !== null || filters.agent !== null
              ? "Try broadening the status, role, repository, agent, or time window filters."
              : "No tracked issue lifecycles have been recorded in the selected time window."
          }
        />
      ) : (
        <Panel
          title="Issue Lifecycles"
          subtitle="Select an issue to inspect its chronological runner + GitHub trace and stage breakdown"
          actions={
            <span className={styles["countBadge"]}>
              {`${issues.length} ${issues.length === 1 ? "issue" : "issues"}`}
            </span>
          }
          flush
        >
          {errorMessage !== null ? (
            <div className={styles["errorBannerWrap"]}>
              <StateNotice
                kind="error"
                title="Issues refresh failed"
                description={errorMessage}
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
                <th scope="col">Updated</th>
              </tr>
            </thead>
            <tbody>
              {issues.map((issue) => {
                const ownerAgent = issue.owner_agent ?? null;
                const prNumber = issue.pr_number ?? null;
                const hasValidPr =
                  prNumber !== null && isPositiveInteger(prNumber);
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
                      <time
                        dateTime={issue.updated_at}
                        title={formatCompactUtc(issue.updated_at)}
                        className={styles["updatedTime"]}
                      >
                        {formatRelativeTime(issue.updated_at)}
                      </time>
                    </td>
                  </tr>
                );
              })}
            </tbody>
          </DataTable>

          {loadMoreError !== null ? (
            <div className={styles["errorBannerWrap"]}>
              <StateNotice
                kind="error"
                title="Unable to load more issues"
                description={loadMoreError}
                onRetry={handleLoadMore}
              />
            </div>
          ) : null}

          {nextCursor !== null && nextCursor.length > 0 ? (
            <div className={styles["paginationFooter"]}>
              <button
                type="button"
                className={styles["loadMoreButton"]}
                onClick={handleLoadMore}
                disabled={isLoadingMore}
              >
                {isLoadingMore ? "Loading more issues…" : "Load more issues"}
              </button>
            </div>
          ) : null}
        </Panel>
      )}
    </div>
  );
}
