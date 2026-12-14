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
  filterRecentEscalationsByScope,
  FLEET_STATUS_ORDER,
  fleetAgentKey,
  isEscalationEvent,
  matchesFleetScope,
  sortFleetAgents,
  upsertFleetAgent,
} from "./fleetHelpers";
import type {
  FleetAgentView,
  FleetScopeFilter,
  RecentEscalationEntry,
} from "./fleetHelpers";
import styles from "./FleetPage.module.css";
import { LiveEventTail } from "./LiveEventTail";

interface FleetSnapshotResult {
  readonly agents: ReadonlyArray<FleetAgentView> | null;
  readonly errorMessage: string | null;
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
      return { agents: result.data.agents, errorMessage: null };
    }
    return {
      agents: null,
      errorMessage: `Unable to load fleet agents (HTTP ${result.response.status})`,
    };
  } catch {
    return {
      agents: null,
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

  const [agents, setAgents] = useState<ReadonlyArray<FleetAgentView>>([]);
  const [isLoading, setIsLoading] = useState<boolean>(true);
  const [errorMessage, setErrorMessage] = useState<string | null>(null);
  const [tailEvents, setTailEvents] = useState<
    ReadonlyArray<TelemetryStreamEvent>
  >([]);
  const [recentEscalations, setRecentEscalations] = useState<
    Readonly<Record<string, RecentEscalationEntry>>
  >({});
  const [trackedScope, setTrackedScope] = useState<FleetScopeFilter>(scope);

  if (trackedScope.repo !== scope.repo || trackedScope.agent !== scope.agent) {
    setTrackedScope(scope);
    setTailEvents((previous) => filterLiveTailEventsByScope(previous, scope));
    setRecentEscalations((previous) =>
      filterRecentEscalationsByScope(previous, scope),
    );
  }

  const activeRef = useRef<boolean>(true);
  const requestSeqRef = useRef<number>(0);

  const applySnapshot = useCallback(
    (requestSeq: number, snapshot: FleetSnapshotResult): void => {
      if (!activeRef.current || requestSeqRef.current !== requestSeq) {
        return;
      }
      if (snapshot.agents !== null) {
        setAgents(snapshot.agents);
      }
      setErrorMessage(snapshot.errorMessage);
      setIsLoading(false);
    },
    [],
  );

  const loadFleet = useCallback((): Promise<void> => {
    const requestSeq = requestSeqRef.current + 1;
    requestSeqRef.current = requestSeq;
    return fetchFleetSnapshot(filters.repo, filters.agent).then((snapshot) => {
      applySnapshot(requestSeq, snapshot);
    });
  }, [filters.repo, filters.agent, applySnapshot]);

  useEffect(() => {
    activeRef.current = true;
    void loadFleet();
    return () => {
      activeRef.current = false;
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
    return subscribeToStream((frame) => {
      if (frame.type === SSE_EVENT_FLEET_UPDATED) {
        const updated = frame.data.agent;
        if (matchesFleetScope(updated, scope)) {
          setAgents((previous) => upsertFleetAgent(previous, updated, scope));
          setErrorMessage(null);
          setIsLoading(false);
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
          if (isEscalationEvent(record.event)) {
            const key = fleetAgentKey(record.repo, record.agent);
            setRecentEscalations((previous) => ({
              ...previous,
              [key]: {
                repo: record.repo,
                agent: record.agent,
                event: record.event,
              },
            }));
          }
        }
      }
    });
  }, [subscribeToStream, scope]);

  const statusCounts = useMemo(() => countByFleetStatus(agents), [agents]);
  const sortedAgents = useMemo(() => sortFleetAgents(agents), [agents]);
  const showRepoBadge = filters.repo === null;

  const handleRetry = useCallback(() => {
    setIsLoading(true);
    void loadFleet();
    void telemetry.refresh();
  }, [loadFleet, telemetry]);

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

      {isLoading && agents.length === 0 ? (
        <StateNotice
          kind="loading"
          title="Loading live agent fleet"
          description="Fetching active runner snapshots from /v1/fleet/agents."
        />
      ) : errorMessage !== null && agents.length === 0 ? (
        <StateNotice
          kind="error"
          title="Unable to load live agent fleet"
          description={errorMessage}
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
          {errorMessage !== null ? (
            <StateNotice
              kind="error"
              title="Fleet refresh failed"
              description={errorMessage}
              onRetry={handleRetry}
            />
          ) : null}
          <div className={styles["agentGrid"]}>
            {sortedAgents.map((entry) => {
              const key = fleetAgentKey(entry.repo, entry.agent);
              return (
                <FleetAgentCard
                  key={key}
                  entry={entry}
                  showRepoBadge={showRepoBadge}
                  searchParams={searchParams}
                  onSelectRepo={setRepo}
                  recentEscalation={recentEscalations[key]?.event ?? null}
                />
              );
            })}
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
