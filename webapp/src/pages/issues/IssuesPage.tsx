import { useCallback, useEffect, useId, useMemo } from "react";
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
import { formatDurationMs, formatRelativeTime } from "../../lib/format";
import { isPositiveInteger } from "../../lib/githubLinks";
import { buildAgentPath, buildIssuePath } from "../../lib/routes";
import { usePaginatedSnapshot } from "../../lib/usePaginatedSnapshot";
import type { PageResult } from "../../lib/usePaginatedSnapshot";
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
} from "./issueHelpers";
import styles from "./IssuesPage.module.css";

const EMPTY_ISSUES: ReadonlyArray<IssueLifecycleSummary> = [];
const ESCALATION_EVENTS = new Set([
  "escalation.triggered",
  "issue.completed",
  "issue.completed_reconciled",
  "pr.merged",
  "pr.merged_reconciled",
]);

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
}): Promise<PageResult<ReadonlyArray<IssueLifecycleSummary>>> {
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
      return {
        data: result.data.issues,
        nextCursor: result.data.next_cursor ?? null,
      };
    }
    return {
      notFound: result.response.status === 404,
      errorMessage: `Unable to load issues (HTTP ${result.response.status})`,
    };
  } catch {
    return {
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

  const {
    data,
    nextCursor: activeNextCursor,
    isLoading,
    isLoadingMore: activeIsLoadingMore,
    errorMessage: activeErrorMessage,
    loadMoreError: activeLoadMoreError,
    loadMore: handleLoadMore,
    retry,
    updateData,
    scheduleRefresh,
  } = usePaginatedSnapshot({
    scopeKey: currentScopeKey,
    getTimeBounds,
    subscribeToRefresh,
    fetchPage: ({ from, to }, cursor) =>
      fetchIssuesPage({
        repo: filters.repo,
        status: statusFilter,
        escalation: escalationFilter,
        agent: filters.agent,
        role: roleFilter,
        from,
        to,
        cursor,
      }),
    append: appendPaginatedIssues,
    ...(escalationFilter !== null ? { coalesceMs: 250 } : {}),
  });
  const activeIssues = data ?? EMPTY_ISSUES;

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
        if (repo !== null && (filters.repo === null || repo === filters.repo)) {
          scheduleRefresh();
        }
      });
    }
    return subscribeToStream((frame) => {
      if (frame.type !== SSE_EVENT_LIFECYCLE_UPDATED) {
        return;
      }
      const updated = frame.data.lifecycle;
      if (filters.repo !== null && updated.repo !== filters.repo) {
        return;
      }
      updateData((prev) => updateVisibleIssueSummary(prev, updated));
    });
  }, [
    subscribeToStream,
    filters.repo,
    escalationFilter,
    scheduleRefresh,
    updateData,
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

  const handleRetry = () => {
    retry(activeIssues.length > 0);
    void telemetry.refresh();
  };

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
