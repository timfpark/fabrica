import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { apiClient } from "../../api/client";
import {
  SSE_EVENT_FLEET_UPDATED,
  SSE_EVENT_TELEMETRY_EVENT,
} from "../../api/stream";
import type { TelemetryStreamEvent } from "../../api/stream";
import { StateNotice, StatusPill } from "../../components";
import { useScopedSnapshot } from "../../lib/useScopedSnapshot";
import type { SnapshotResult } from "../../lib/useScopedSnapshot";
import { useShell } from "../../shell/ShellContext";
import { FleetAgentCard } from "./FleetAgentCard";
import {
  appendLiveTailEvent,
  countByFleetStatus,
  filterLiveTailEventsByScope,
  FLEET_STATUS_ORDER,
  fleetAgentKey,
  matchesFleetScope,
  sortFleetAgents,
  upsertFleetAgent,
} from "./fleetHelpers";
import type { FleetAgentView, FleetScopeFilter } from "./fleetHelpers";
import styles from "./FleetPage.module.css";
import { LiveEventTail } from "./LiveEventTail";

const EMPTY_AGENTS: ReadonlyArray<FleetAgentView> = [];

function overlayFleetUpdates(
  agents: ReadonlyArray<FleetAgentView>,
  updates: ReadonlyMap<string, FleetAgentView>,
): ReadonlyArray<FleetAgentView> {
  if (updates.size === 0) {
    return agents;
  }
  const byKey = new Map(
    agents.map((entry) => [fleetAgentKey(entry.repo, entry.agent), entry]),
  );
  for (const [key, updated] of updates) {
    byKey.set(key, updated);
  }
  return [...byKey.values()];
}

async function fetchFleetSnapshot(
  repo: string | null,
  agent: string | null,
  updates: ReadonlyMap<string, FleetAgentView>,
): Promise<SnapshotResult<ReadonlyArray<FleetAgentView>>> {
  const query: { repo?: string; agent?: string } = {};
  if (repo !== null) {
    query.repo = repo;
  }
  if (agent !== null) {
    query.agent = agent;
  }

  const result = await apiClient.GET("/v1/fleet/agents", {
    params: { query },
  });
  if (result.data !== undefined) {
    return {
      data: overlayFleetUpdates(result.data.agents, updates),
      notFound: false,
      errorMessage: null,
    };
  }
  return {
    data: null,
    notFound: result.response.status === 404,
    errorMessage: `Unable to load fleet agents (HTTP ${result.response.status})`,
  };
}

export function FleetPage() {
  const {
    filters,
    searchParams,
    setRepo,
    telemetry,
    subscribeToStream,
    subscribeToRefresh,
  } = useShell();

  const scope = useMemo<FleetScopeFilter>(
    () => ({ repo: filters.repo, agent: filters.agent }),
    [filters.repo, filters.agent],
  );
  const currentScopeKey = useMemo(
    () => JSON.stringify([filters.repo, filters.agent]),
    [filters.repo, filters.agent],
  );

  const [tailEvents, setTailEvents] = useState<
    ReadonlyArray<TelemetryStreamEvent>
  >([]);
  const [trackedScope, setTrackedScope] = useState<FleetScopeFilter>(scope);

  if (trackedScope.repo !== scope.repo || trackedScope.agent !== scope.agent) {
    setTrackedScope(scope);
    setTailEvents((previous) => filterLiveTailEventsByScope(previous, scope));
  }

  const pendingUpdatesRef = useRef<Map<string, FleetAgentView> | null>(null);
  const {
    data,
    errorMessage: activeErrorMessage,
    isLoading,
    retry: handleRetry,
    mutateData,
  } = useScopedSnapshot({
    scopeKey: currentScopeKey,
    load: async () => {
      // Only the newest request owns the buffer for frames received in flight.
      const updates = new Map<string, FleetAgentView>();
      pendingUpdatesRef.current = updates;
      try {
        return await fetchFleetSnapshot(scope.repo, scope.agent, updates);
      } finally {
        if (pendingUpdatesRef.current === updates) {
          pendingUpdatesRef.current = null;
        }
      }
    },
    networkErrorMessage: "Unable to reach /v1/fleet/agents telemetry endpoint",
    subscribeToRefresh,
    onRetry: () => void telemetry.refresh(),
  });
  const activeAgents = data ?? EMPTY_AGENTS;

  useEffect(() => {
    return subscribeToStream((frame) => {
      if (frame.type === SSE_EVENT_FLEET_UPDATED) {
        const updated = frame.data.agent;
        if (matchesFleetScope(updated, scope)) {
          pendingUpdatesRef.current?.set(
            fleetAgentKey(updated.repo, updated.agent),
            updated,
          );
          mutateData((agents) => upsertFleetAgent(agents, updated, scope));
        }
        return;
      }

      if (frame.type === SSE_EVENT_TELEMETRY_EVENT) {
        const { record } = frame.data;
        if (
          matchesFleetScope({ repo: record.repo, agent: record.agent }, scope)
        ) {
          setTailEvents((previous) =>
            appendLiveTailEvent(previous, frame.data),
          );
        }
      }
    });
  }, [subscribeToStream, scope, mutateData]);

  const statusCounts = useMemo(
    () => countByFleetStatus(activeAgents),
    [activeAgents],
  );
  const sortedAgents = useMemo(
    () => sortFleetAgents(activeAgents),
    [activeAgents],
  );
  const showRepoBadge = filters.repo === null;

  const handleClearTail = useCallback(() => {
    setTailEvents([]);
  }, []);

  return (
    <div className={styles["page"]}>
      <header className={styles["header"]}>
        <div>
          <h1 className={styles["title"]}>Live Agent Fleet</h1>
          <p className={styles["description"]}>
            Real-time per-(repo, agent) liveness, active stages, and live event
            tail.
          </p>
        </div>
      </header>

      <section
        className={styles["summaryStrip"]}
        aria-label="Fleet liveness summary"
      >
        {FLEET_STATUS_ORDER.map((status) => (
          <div
            key={status}
            className={styles["summaryCard"]}
            data-testid={`fleet-summary-${status}`}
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
          title="Loading live agent fleet"
          description="Fetching active runner snapshots from /v1/fleet/agents."
        />
      ) : activeErrorMessage !== null && activeAgents.length === 0 ? (
        <StateNotice
          kind="error"
          title="Unable to load live agent fleet"
          description={activeErrorMessage}
          onRetry={handleRetry}
        />
      ) : sortedAgents.length === 0 ? (
        <StateNotice
          kind="empty"
          title="No agents reporting for this scope"
          description={
            filters.repo !== null || filters.agent !== null
              ? "No fleet snapshots match the active repository or agent filters."
              : "Start a Fabrica runner with telemetry shipping enabled to see live agent status here."
          }
        />
      ) : (
        <section
          className={styles["fleetSection"]}
          aria-label="Active fleet agents"
        >
          {activeErrorMessage !== null ? (
            <StateNotice
              kind="error"
              title="Fleet refresh failed"
              description={activeErrorMessage}
              onRetry={handleRetry}
            />
          ) : null}
          <div className={styles["agentGrid"]}>
            {sortedAgents.map((entry) => (
              <FleetAgentCard
                key={fleetAgentKey(entry.repo, entry.agent)}
                entry={entry}
                showRepoBadge={showRepoBadge}
                searchParams={searchParams}
                onSelectRepo={setRepo}
              />
            ))}
          </div>
        </section>
      )}

      <LiveEventTail
        events={tailEvents}
        scope={scope}
        showRepoBadge={showRepoBadge}
        searchParams={searchParams}
        onSelectRepo={setRepo}
        onClearEvents={handleClearTail}
      />
    </div>
  );
}
