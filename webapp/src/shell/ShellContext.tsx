import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useRef,
  useState,
} from "react";
import type { ReactNode } from "react";
import { useLocation } from "react-router";
import {
  createLiveStreamController,
  SSE_EVENT_FLEET_UPDATED,
} from "../api/stream";
import type {
  HydrationReason,
  LiveStreamController,
  StreamConnectionStatus,
  TelemetryStreamFrame,
} from "../api/stream";
import { resolveTimeBounds, useFilterState } from "../lib/filters";
import type { FilterController, TimeBounds } from "../lib/filters";
import { useShellTelemetry } from "./useShellTelemetry";
import type { ShellTelemetryState } from "./useShellTelemetry";

export type { StreamConnectionStatus };

export type StreamFrameListener = (frame: TelemetryStreamFrame) => void;
export type StreamRefreshListener = (reason: HydrationReason) => void;

export interface ShellContextValue {
  readonly filters: FilterController["filters"];
  readonly searchParams: FilterController["searchParams"];
  readonly setRepo: FilterController["setRepo"];
  readonly setAgent: FilterController["setAgent"];
  readonly setWindowPreset: FilterController["setWindowPreset"];
  readonly setCustomRange: FilterController["setCustomRange"];
  readonly getTimeBounds: () => TimeBounds;
  readonly streamStatus: StreamConnectionStatus;
  readonly onRetryStream: (() => void) | undefined;
  readonly telemetry: ShellTelemetryState;
  readonly subscribeToStream: (listener: StreamFrameListener) => () => void;
  readonly subscribeToRefresh: (listener: StreamRefreshListener) => () => void;
}

const ShellContext = createContext<ShellContextValue | null>(null);

export interface ShellProviderProps {
  readonly streamStatus?: StreamConnectionStatus;
  readonly onRetryStream?: () => void;
  readonly children: ReactNode;
}

function extractRouteAgent(pathname: string): string | null {
  const match = /^\/agents\/([^/]+)$/.exec(pathname);
  const rawSegment = match?.[1];
  if (rawSegment === undefined || rawSegment.length === 0) {
    return null;
  }
  try {
    const decoded = decodeURIComponent(rawSegment).trim();
    return decoded.length > 0 ? decoded : null;
  } catch {
    return rawSegment;
  }
}

/**
 * Resolves the `agent` query parameter passed to `/v1/stream/events`.
 * `/kpis` Band 1 (Live Floor Capacity) is repository-wide even when an
 * analytical `?agent=` filter is active for Bands 2–3, so `/kpis` omits
 * `agent` from SSE. Outstanding issues can also change through events from
 * another agent or the reconciler, regardless of the participant filter.
 */
function resolveEffectiveStreamAgent(
  pathname: string,
  filterAgent: string | null,
  outstanding: boolean,
): string | null {
  const routeAgent = extractRouteAgent(pathname);
  if (routeAgent !== null) {
    return routeAgent;
  }
  const normalizedPath =
    pathname.length > 1 && pathname.endsWith("/")
      ? pathname.slice(0, -1)
      : pathname;
  if (
    normalizedPath === "/kpis" ||
    (normalizedPath === "/issues" && outstanding)
  ) {
    return null;
  }
  return filterAgent;
}

export function ShellProvider({
  streamStatus: streamStatusOverride,
  onRetryStream: onRetryStreamOverride,
  children,
}: ShellProviderProps) {
  const { pathname } = useLocation();
  const filterController = useFilterState();
  const useLiveController = streamStatusOverride === undefined;

  const telemetry = useShellTelemetry(
    filterController.filters.repo,
    filterController.filters.agent,
    { skipInitialFetch: useLiveController },
  );

  const [liveStreamStatus, setLiveStreamStatus] =
    useState<StreamConnectionStatus>("reconnecting");

  const controllerRef = useRef<LiveStreamController | null>(null);
  const frameListenersRef = useRef<Set<StreamFrameListener>>(new Set());
  const refreshListenersRef = useRef<Set<StreamRefreshListener>>(new Set());
  const telemetryRefreshRef = useRef(telemetry.refresh);
  const applyFleetUpdateRef = useRef(telemetry.applyFleetUpdate);

  useEffect(() => {
    telemetryRefreshRef.current = telemetry.refresh;
  }, [telemetry.refresh]);

  useEffect(() => {
    applyFleetUpdateRef.current = telemetry.applyFleetUpdate;
  }, [telemetry.applyFleetUpdate]);

  const effectiveStreamAgent = resolveEffectiveStreamAgent(
    pathname,
    filterController.filters.agent,
    filterController.searchParams.get("escalation") === "outstanding",
  );
  const initialRepoRef = useRef(filterController.filters.repo);
  const initialAgentRef = useRef(effectiveStreamAgent);
  const initialPathnameRef = useRef(pathname);

  useEffect(() => {
    if (!useLiveController) {
      controllerRef.current = null;
      return undefined;
    }

    const controller = createLiveStreamController({
      scope: {
        repo: initialRepoRef.current,
        agent: initialAgentRef.current,
      },
      pathname: initialPathnameRef.current,
      hydrate: async (reason) => {
        await telemetryRefreshRef.current();
        for (const listener of refreshListenersRef.current) {
          listener(reason);
        }
      },
      onFrame: (frame) => {
        if (frame.type === SSE_EVENT_FLEET_UPDATED) {
          applyFleetUpdateRef.current(frame.data.agent);
        }
        for (const listener of frameListenersRef.current) {
          listener(frame);
        }
      },
      onStatusChange: (nextStatus) => {
        setLiveStreamStatus(nextStatus);
      },
    });

    controllerRef.current = controller;
    setLiveStreamStatus(controller.getStatus());
    controller.start();

    return () => {
      controller.stop();
      if (controllerRef.current === controller) {
        controllerRef.current = null;
      }
    };
  }, [useLiveController]);

  useEffect(() => {
    controllerRef.current?.updateScope({
      repo: filterController.filters.repo,
      agent: effectiveStreamAgent,
    });
  }, [filterController.filters.repo, effectiveStreamAgent]);

  useEffect(() => {
    controllerRef.current?.updateRoute(pathname);
  }, [pathname]);

  const handleManualRetry = useCallback(() => {
    if (onRetryStreamOverride !== undefined) {
      onRetryStreamOverride();
      return;
    }
    if (controllerRef.current !== null) {
      controllerRef.current.retry();
      return;
    }
    void telemetryRefreshRef.current();
  }, [onRetryStreamOverride]);

  const subscribeToStream = useCallback(
    (listener: StreamFrameListener): (() => void) => {
      frameListenersRef.current.add(listener);
      return () => {
        frameListenersRef.current.delete(listener);
      };
    },
    [],
  );

  const subscribeToRefresh = useCallback(
    (listener: StreamRefreshListener): (() => void) => {
      refreshListenersRef.current.add(listener);
      return () => {
        refreshListenersRef.current.delete(listener);
      };
    },
    [],
  );

  const getTimeBounds = useCallback(
    (): TimeBounds =>
      resolveTimeBounds({
        window: filterController.filters.window,
        from: filterController.filters.from,
        to: filterController.filters.to,
      }),
    [
      filterController.filters.window,
      filterController.filters.from,
      filterController.filters.to,
    ],
  );

  const effectiveStreamStatus = streamStatusOverride ?? liveStreamStatus;
  const effectiveOnRetryStream =
    onRetryStreamOverride !== undefined || useLiveController
      ? handleManualRetry
      : undefined;

  const value = useMemo<ShellContextValue>(
    () => ({
      filters: filterController.filters,
      searchParams: filterController.searchParams,
      setRepo: filterController.setRepo,
      setAgent: filterController.setAgent,
      setWindowPreset: filterController.setWindowPreset,
      setCustomRange: filterController.setCustomRange,
      getTimeBounds,
      streamStatus: effectiveStreamStatus,
      onRetryStream: effectiveOnRetryStream,
      telemetry,
      subscribeToStream,
      subscribeToRefresh,
    }),
    [
      filterController,
      getTimeBounds,
      effectiveStreamStatus,
      effectiveOnRetryStream,
      telemetry,
      subscribeToStream,
      subscribeToRefresh,
    ],
  );

  return (
    <ShellContext.Provider value={value}>{children}</ShellContext.Provider>
  );
}

export function useShell(): ShellContextValue {
  const ctx = useContext(ShellContext);
  if (ctx === null) {
    throw new Error("useShell must be used inside a ShellProvider");
  }
  return ctx;
}
