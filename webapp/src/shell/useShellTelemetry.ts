import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { apiClient } from "../api/client";
import type { components } from "../api/client";
import { isValidRepoSlug } from "../lib/githubLinks";

export type HealthResponse = components["schemas"]["HealthResponse"];
export type FleetAgentView = components["schemas"]["FleetAgentView"];

export const RECONCILER_STALE_THRESHOLD_MS = 5 * 60 * 1000;

export interface StalenessSummary {
  readonly isStale: boolean;
  readonly healthDegraded: boolean;
  readonly healthError: string | null;
  readonly staleAgents: ReadonlyArray<FleetAgentView>;
  readonly offlineAgents: ReadonlyArray<FleetAgentView>;
  readonly laggingRepos: ReadonlyArray<{
    readonly repo: string;
    readonly lastSyncedAt: string | null;
  }>;
  readonly latestSyncAt: string | null;
}

export interface ShellTelemetryState {
  readonly health: HealthResponse | null;
  readonly healthError: string | null;
  readonly isLoadingHealth: boolean;
  readonly fleetAgents: ReadonlyArray<FleetAgentView>;
  readonly availableRepos: ReadonlyArray<string>;
  readonly availableAgents: ReadonlyArray<string>;
  readonly staleness: StalenessSummary;
  readonly refresh: () => Promise<void>;
  readonly applyFleetUpdate: (updated: FleetAgentView) => void;
}

export function evaluateStaleness(
  health: HealthResponse | null,
  healthError: string | null,
  fleetAgents: ReadonlyArray<FleetAgentView>,
  selectedRepo: string | null,
  nowMs: number = Date.now(),
): StalenessSummary {
  const scopedAgents =
    selectedRepo !== null
      ? fleetAgents.filter((entry) => entry.repo === selectedRepo)
      : fleetAgents;

  const staleAgents = scopedAgents.filter((entry) => entry.status === "stale");
  const offlineAgents = scopedAgents.filter(
    (entry) => entry.status === "offline",
  );

  const repoSyncList = health?.repo_sync ?? [];
  const scopedRepoSync =
    selectedRepo !== null
      ? repoSyncList.filter((entry) => entry.repo === selectedRepo)
      : repoSyncList;

  const laggingRepos: Array<{
    readonly repo: string;
    readonly lastSyncedAt: string | null;
  }> = [];

  let latestSyncMs = -1;
  let latestSyncAt: string | null = null;

  for (const entry of scopedRepoSync) {
    const syncIso = entry.last_synced_at ?? null;
    if (syncIso === null) {
      laggingRepos.push({ repo: entry.repo, lastSyncedAt: null });
      continue;
    }
    const parsed = Date.parse(syncIso);
    if (Number.isNaN(parsed)) {
      laggingRepos.push({ repo: entry.repo, lastSyncedAt: syncIso });
      continue;
    }
    if (parsed > latestSyncMs) {
      latestSyncMs = parsed;
      latestSyncAt = syncIso;
    }
    if (nowMs - parsed > RECONCILER_STALE_THRESHOLD_MS) {
      laggingRepos.push({ repo: entry.repo, lastSyncedAt: syncIso });
    }
  }

  const healthDegraded =
    health !== null && health.status.toLowerCase() !== "ok";

  const isStale =
    healthError !== null ||
    healthDegraded ||
    staleAgents.length > 0 ||
    offlineAgents.length > 0 ||
    laggingRepos.length > 0;

  return {
    isStale,
    healthDegraded,
    healthError,
    staleAgents,
    offlineAgents,
    laggingRepos,
    latestSyncAt,
  };
}

interface ShellSnapshotResult {
  readonly health: HealthResponse | null;
  readonly healthError: string | null;
  readonly fleetAgents: ReadonlyArray<FleetAgentView> | null;
}

async function fetchShellSnapshot(): Promise<ShellSnapshotResult> {
  const [healthResult, fleetResult] = await Promise.all([
    apiClient.GET("/v1/health").catch(() => null),
    apiClient.GET("/v1/fleet/agents").catch(() => null),
  ]);

  let health: HealthResponse | null = null;
  let healthError: string | null = null;
  if (healthResult !== null && healthResult.data !== undefined) {
    health = healthResult.data;
  } else {
    const status = healthResult?.response.status;
    healthError =
      status !== undefined
        ? `Telemetry health endpoint returned HTTP ${status}`
        : "Unable to reach /v1/health telemetry endpoint";
  }

  const fleetAgents =
    fleetResult !== null && fleetResult.data !== undefined
      ? fleetResult.data.agents
      : null;

  return { health, healthError, fleetAgents };
}

export function useShellTelemetry(
  selectedRepo: string | null,
  selectedAgent: string | null,
  options?: { readonly skipInitialFetch?: boolean },
): ShellTelemetryState {
  const skipInitialFetch = options?.skipInitialFetch ?? false;
  const [health, setHealth] = useState<HealthResponse | null>(null);
  const [healthError, setHealthError] = useState<string | null>(null);
  const [isLoadingHealth, setIsLoadingHealth] = useState<boolean>(true);
  const [fleetAgents, setFleetAgents] = useState<ReadonlyArray<FleetAgentView>>(
    [],
  );
  const activeRef = useRef<boolean>(true);
  const requestSeqRef = useRef<number>(0);

  const applySnapshot = useCallback(
    (requestSeq: number, snapshot: ShellSnapshotResult): void => {
      if (!activeRef.current || requestSeqRef.current !== requestSeq) {
        return;
      }
      setHealth(snapshot.health);
      setHealthError(snapshot.healthError);
      if (snapshot.fleetAgents !== null) {
        setFleetAgents(snapshot.fleetAgents);
      }
      setIsLoadingHealth(false);
    },
    [],
  );

  const refresh = useCallback((): Promise<void> => {
    const requestSeq = requestSeqRef.current + 1;
    requestSeqRef.current = requestSeq;
    setIsLoadingHealth(true);
    return fetchShellSnapshot().then((snapshot) => {
      applySnapshot(requestSeq, snapshot);
    });
  }, [applySnapshot]);

  const applyFleetUpdate = useCallback((updated: FleetAgentView): void => {
    setFleetAgents((previous) => {
      const idx = previous.findIndex(
        (entry) => entry.repo === updated.repo && entry.agent === updated.agent,
      );
      if (idx === -1) {
        return [...previous, updated];
      }
      const next = previous.slice();
      next[idx] = updated;
      return next;
    });
  }, []);

  useEffect(() => {
    activeRef.current = true;
    if (!skipInitialFetch) {
      const requestSeq = requestSeqRef.current + 1;
      requestSeqRef.current = requestSeq;

      void fetchShellSnapshot().then((snapshot) => {
        applySnapshot(requestSeq, snapshot);
      });
    }

    return () => {
      activeRef.current = false;
    };
  }, [applySnapshot, skipInitialFetch]);

  const availableRepos = useMemo(() => {
    const repoSet = new Set<string>();
    if (health !== null) {
      for (const entry of health.repo_sync) {
        if (isValidRepoSlug(entry.repo)) {
          repoSet.add(entry.repo);
        }
      }
    }
    for (const agent of fleetAgents) {
      if (isValidRepoSlug(agent.repo)) {
        repoSet.add(agent.repo);
      }
    }
    if (selectedRepo !== null && isValidRepoSlug(selectedRepo)) {
      repoSet.add(selectedRepo);
    }
    return Array.from(repoSet).sort((a, b) => a.localeCompare(b));
  }, [health, fleetAgents, selectedRepo]);

  const availableAgents = useMemo(() => {
    const agentSet = new Set<string>();
    for (const entry of fleetAgents) {
      if (selectedRepo === null || entry.repo === selectedRepo) {
        if (entry.agent.length > 0) {
          agentSet.add(entry.agent);
        }
      }
    }
    if (selectedAgent !== null && selectedAgent.length > 0) {
      agentSet.add(selectedAgent);
    }
    return Array.from(agentSet).sort((a, b) => a.localeCompare(b));
  }, [fleetAgents, selectedRepo, selectedAgent]);

  const staleness = useMemo(
    () => evaluateStaleness(health, healthError, fleetAgents, selectedRepo),
    [health, healthError, fleetAgents, selectedRepo],
  );

  return {
    health,
    healthError,
    isLoadingHealth,
    fleetAgents,
    availableRepos,
    availableAgents,
    staleness,
    refresh,
    applyFleetUpdate,
  };
}
