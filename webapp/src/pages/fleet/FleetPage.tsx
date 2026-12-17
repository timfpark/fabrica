import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { apiClient } from "../../api/client";
import {
  SSE_EVENT_FLEET_UPDATED,
  SSE_EVENT_TELEMETRY_EVENT,
} from "../../api/stream";
import type { TelemetryStreamEvent } from "../../api/stream";
import { StateNotice, StatusPill } from "../../components";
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

interface FleetSnapshotResult {
  readonly agents: ReadonlyArray<FleetAgentView> | null;
  readonly notFound: boolean;
  readonly errorMessage: string | null;
}

interface FleetSnapshotState {
  readonly key: string;
  readonly agents: ReadonlyArray<FleetAgentView>;
  readonly errorMessage: string | null;
}

const EMPTY_AGENTS: ReadonlyArray<FleetAgentView> = [];

function overlayFleetUpdates(
  agents: ReadonlyArray<FleetAgentView>,
  updates: ReadonlyMap<string, FleetAgentView> | null,
): ReadonlyArray<FleetAgentView> {
  if (updates === null || updates.size === 0) {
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
): Promise<FleetSnapshotResult> {
  const query: { repo?: string; agent?: string } = {};
  if (repo !== null) {
    query.repo = repo;
  }
  if (agent !== null) {
    query.agent = agent;
  }

  try {
    const result = await apiClient.GET("/v1/fleet/agents", {
      params: { query },
    });
    if (result.data !== undefined) {
      return {
        agents: result.data.agents,
        notFound: false,
        errorMessage: null,
      };
    }
    return {
      agents: null,
      notFound: result.response.status === 404,
      errorMessage: `Unable to load fleet agents (HTTP ${result.response.status})`,
    };
  } catch {
    return {
      agents: null,
      notFound: false,
      errorMessage: "Unable to reach /v1/fleet/agents telemetry endpoint",
    };
  }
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

  const [snapshotState, setSnapshotState] = useState<FleetSnapshotState | null>(
    null,
  );
  const [tailEvents, setTailEvents] = useState<
    ReadonlyArray<TelemetryStreamEvent>
  >([]);
  const [trackedScope, setTrackedScope] = useState<FleetScopeFilter>(scope);

  if (trackedScope.repo !== scope.repo || trackedScope.agent !== scope.agent) {
    setTrackedScope(scope);
    setSnapshotState(null);
    setTailEvents((previous) => filterLiveTailEventsByScope(previous, scope));
  }

  const isCurrentLoaded = snapshotState?.key === currentScopeKey;
  const activeAgents = isCurrentLoaded ? snapshotState.agents : EMPTY_AGENTS;
  const activeErrorMessage = isCurrentLoaded
    ? snapshotState.errorMessage
    : null;
  const isLoading = !isCurrentLoaded;

  const activeRef = useRef<boolean>(true);
  const requestSeqRef = useRef<number>(0);
  const pendingUpdatesRef = useRef<Map<string, FleetAgentView> | null>(null);

  const applySnapshot = useCallback(
    (
      requestSeq: number,
      targetKey: string,
      snapshot: FleetSnapshotResult,
    ): void => {
      if (!activeRef.current || requestSeqRef.current !== requestSeq) {
        return;
      }
      const updates = pendingUpdatesRef.current;
      pendingUpdatesRef.current = null;
      setSnapshotState((prev) => {
        if (snapshot.agents !== null) {
          return {
            key: targetKey,
            agents: overlayFleetUpdates(snapshot.agents, updates),
            errorMessage: null,
          };
        }
        const retainPrevious =
          !snapshot.notFound && prev !== null && prev.key === targetKey;
        return {
          key: targetKey,
          agents: retainPrevious ? prev.agents : EMPTY_AGENTS,
          errorMessage: snapshot.errorMessage,
        };
      });
    },
    [],
  );

  const loadFleet = useCallback((): Promise<void> => {
    const requestSeq = requestSeqRef.current + 1;
    requestSeqRef.current = requestSeq;
    pendingUpdatesRef.current = new Map();
    const targetKey = currentScopeKey;
    return fetchFleetSnapshot(filters.repo, filters.agent).then((snapshot) => {
      applySnapshot(requestSeq, targetKey, snapshot);
    });
  }, [currentScopeKey, filters.repo, filters.agent, applySnapshot]);

  useEffect(() => {
    activeRef.current = true;
    void loadFleet();
    return () => {
      activeRef.current = false;
      requestSeqRef.current += 1;
      pendingUpdatesRef.current = null;
    };
  }, [loadFleet]);

  useEffect(() => {
    return subscribeToRefresh((reason) => {
      if (reason === "initial" || reason === "scope_change") {
        return;
      }
      void loadFleet();
    });
  }, [subscribeToRefresh, loadFleet]);

  useEffect(() => {
    const targetKey = currentScopeKey;
    return subscribeToStream((frame) => {
      if (frame.type === SSE_EVENT_FLEET_UPDATED) {
        const updated = frame.data.agent;
        if (matchesFleetScope(updated, scope)) {
          pendingUpdatesRef.current?.set(
            fleetAgentKey(updated.repo, updated.agent),
            updated,
          );
          setSnapshotState((prev) => {
            if (prev === null || prev.key !== targetKey) {
              return prev;
            }
            return {
              ...prev,
              agents: upsertFleetAgent(prev.agents, updated, scope),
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
          setTailEvents((previous) =>
            appendLiveTailEvent(previous, frame.data),
          );
        }
      }
    });
  }, [subscribeToStream, scope, currentScopeKey]);

  const statusCounts = useMemo(
    () => countByFleetStatus(activeAgents),
    [activeAgents],
  );
  const sortedAgents = useMemo(
    () => sortFleetAgents(activeAgents),
    [activeAgents],
  );
  const showRepoBadge = filters.repo === null;

  const handleRetry = useCallback(() => {
    setSnapshotState((prev) =>
      prev !== null && prev.key === currentScopeKey && prev.agents.length > 0
        ? { ...prev, errorMessage: null }
        : null,
    );
    void loadFleet();
    void telemetry.refresh();
  }, [currentScopeKey, loadFleet, telemetry]);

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
