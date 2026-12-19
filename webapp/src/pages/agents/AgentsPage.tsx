import { useMemo } from "react";
import { Link } from "react-router";
import { apiClient } from "../../api/client";
import {
  DataTable,
  dataTableClasses,
  Panel,
  RepoBadge,
  StateNotice,
  StatusPill,
} from "../../components";
import { formatCompactUtc, formatRelativeTime } from "../../lib/format";
import { buildAgentPath } from "../../lib/routes";
import { useScopedSnapshot } from "../../lib/useScopedSnapshot";
import type { SnapshotResult } from "../../lib/useScopedSnapshot";
import { useShell } from "../../shell/ShellContext";
import {
  countRosterByStatus,
  formatAiCredits,
  formatCount,
  ROSTER_STATUS_PRECEDENCE,
  sortAgentRoster,
} from "./agentHelpers";
import type { AgentRosterSummary } from "./agentHelpers";
import styles from "./AgentsPage.module.css";

const EMPTY_AGENTS: ReadonlyArray<AgentRosterSummary> = [];

async function fetchAgentsRoster(
  repo: string | null,
  from: string,
  to: string,
): Promise<SnapshotResult<ReadonlyArray<AgentRosterSummary>>> {
  const query: { repo?: string; from?: string; to?: string } = {
    from,
    to,
  };
  if (repo !== null) {
    query.repo = repo;
  }

  const result = await apiClient.GET("/v1/agents", {
    params: { query },
  });
  if (result.data !== undefined) {
    return { data: result.data.agents, notFound: false, errorMessage: null };
  }
  return {
    data: null,
    notFound: result.response.status === 404,
    errorMessage: `Unable to load agent roster (HTTP ${result.response.status})`,
  };
}

export function AgentsPage() {
  const {
    filters,
    searchParams,
    setRepo,
    getTimeBounds,
    telemetry,
    subscribeToRefresh,
  } = useShell();

  const currentScopeKey = useMemo(
    () =>
      JSON.stringify([filters.repo, filters.window, filters.from, filters.to]),
    [filters.repo, filters.window, filters.from, filters.to],
  );

  const {
    data,
    errorMessage: activeErrorMessage,
    isLoading,
    retry: handleRetry,
  } = useScopedSnapshot({
    scopeKey: currentScopeKey,
    load: () => {
      const { from, to } = getTimeBounds();
      return fetchAgentsRoster(filters.repo, from, to);
    },
    networkErrorMessage: "Unable to reach /v1/agents telemetry endpoint",
    subscribeToRefresh,
    onRetry: () => void telemetry.refresh(),
  });
  const activeAgents = data ?? EMPTY_AGENTS;

  const sortedAgents = useMemo(
    () => sortAgentRoster(activeAgents),
    [activeAgents],
  );
  const statusCounts = useMemo(
    () => countRosterByStatus(activeAgents),
    [activeAgents],
  );

  return (
    <div className={styles["page"]}>
      <header className={styles["header"]}>
        <div>
          <h1 className={styles["title"]}>Agents</h1>
          <p className={styles["description"]}>
            {filters.repo !== null
              ? `Agent activity roster scoped to ${filters.repo}.`
              : "Fleet-wide agent roster grouped by unique identity across all repositories."}
          </p>
        </div>
      </header>

      <section
        className={styles["summaryStrip"]}
        aria-label="Agent roster liveness summary"
      >
        {ROSTER_STATUS_PRECEDENCE.map((status) => (
          <div
            key={status}
            className={styles["summaryCard"]}
            data-testid={`agents-summary-${status}`}
          >
            <StatusPill status={status} />
            <span className={styles["summaryCount"]}>
              {statusCounts[status]}
            </span>
          </div>
        ))}
      </section>

      {isLoading ? (
        <StateNotice
          kind="loading"
          title="Loading agent roster"
          description="Fetching grouped agent activity from /v1/agents."
        />
      ) : activeErrorMessage !== null && activeAgents.length === 0 ? (
        <StateNotice
          kind="error"
          title="Unable to load agent roster"
          description={activeErrorMessage}
          onRetry={handleRetry}
        />
      ) : sortedAgents.length === 0 ? (
        <StateNotice
          kind="empty"
          title="No agents recorded for this scope"
          description={
            filters.repo !== null
              ? "No agent activity matches the selected repository and time window."
              : "No agent activity has been recorded in the selected time window."
          }
        />
      ) : (
        <Panel
          title="Agent Roster"
          subtitle="Rolled-up liveness (active > stale > idle > unmonitored > offline) and activity totals"
          actions={
            <span className={styles["countBadge"]}>
              {`${sortedAgents.length} ${sortedAgents.length === 1 ? "agent" : "agents"}`}
            </span>
          }
          flush
        >
          {activeErrorMessage !== null ? (
            <div className={styles["errorBannerWrap"]}>
              <StateNotice
                kind="error"
                title="Roster refresh failed"
                description={activeErrorMessage}
                onRetry={handleRetry}
              />
            </div>
          ) : null}

          <DataTable caption="Grouped agent activity roster">
            <thead>
              <tr>
                <th scope="col">Agent</th>
                <th scope="col">Status</th>
                <th scope="col">Repositories</th>
                <th scope="col" className={dataTableClasses.numeric}>
                  Active
                </th>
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
                  AI Credits
                </th>
                <th scope="col">Last seen</th>
              </tr>
            </thead>
            <tbody>
              {sortedAgents.map((row) => (
                <tr key={row.agent}>
                  <td>
                    <Link
                      to={buildAgentPath(row.agent, searchParams)}
                      className={styles["agentLink"]}
                    >
                      {row.agent}
                    </Link>
                  </td>
                  <td>
                    <StatusPill status={row.overall_status} />
                  </td>
                  <td>
                    {row.repos.length > 0 ? (
                      <div className={styles["repoList"]}>
                        {row.repos.map((repo) => (
                          <RepoBadge
                            key={repo}
                            repo={repo}
                            onSelect={setRepo}
                          />
                        ))}
                      </div>
                    ) : (
                      <span className={styles["muted"]}>—</span>
                    )}
                  </td>
                  <td className={dataTableClasses.numeric}>
                    {formatCount(row.active_issue_count)}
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
                    {formatAiCredits(row.total_ai_credits)}
                  </td>
                  <td className={dataTableClasses.mono}>
                    <time
                      dateTime={row.last_seen_at}
                      title={formatCompactUtc(row.last_seen_at)}
                    >
                      {formatRelativeTime(row.last_seen_at)}
                    </time>
                  </td>
                </tr>
              ))}
            </tbody>
          </DataTable>
        </Panel>
      )}
    </div>
  );
}
