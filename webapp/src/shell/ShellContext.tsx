import { createContext, useContext, useMemo } from "react";
import type { ReactNode } from "react";
import { resolveTimeBounds, useFilterState } from "../lib/filters";
import type { FilterController, TimeBounds } from "../lib/filters";
import { useShellTelemetry } from "./useShellTelemetry";
import type { ShellTelemetryState } from "./useShellTelemetry";

export type StreamConnectionStatus =
  "live" | "reconnecting" | "polling" | "offline";

export interface ShellContextValue {
  readonly filters: FilterController["filters"];
  readonly searchParams: FilterController["searchParams"];
  readonly setRepo: FilterController["setRepo"];
  readonly setAgent: FilterController["setAgent"];
  readonly setWindowPreset: FilterController["setWindowPreset"];
  readonly setCustomRange: FilterController["setCustomRange"];
  readonly timeBounds: TimeBounds;
  readonly streamStatus: StreamConnectionStatus;
  readonly onRetryStream: (() => void) | undefined;
  readonly telemetry: ShellTelemetryState;
}

const ShellContext = createContext<ShellContextValue | null>(null);

export interface ShellProviderProps {
  readonly streamStatus?: StreamConnectionStatus;
  readonly onRetryStream?: () => void;
  readonly children: ReactNode;
}

export function ShellProvider({
  streamStatus = "live",
  onRetryStream,
  children,
}: ShellProviderProps) {
  const filterController = useFilterState();
  const telemetry = useShellTelemetry(
    filterController.filters.repo,
    filterController.filters.agent,
  );

  const timeBounds = useMemo(
    () => resolveTimeBounds(filterController.filters),
    [filterController.filters],
  );

  const value = useMemo<ShellContextValue>(
    () => ({
      filters: filterController.filters,
      searchParams: filterController.searchParams,
      setRepo: filterController.setRepo,
      setAgent: filterController.setAgent,
      setWindowPreset: filterController.setWindowPreset,
      setCustomRange: filterController.setCustomRange,
      timeBounds,
      streamStatus,
      onRetryStream,
      telemetry,
    }),
    [filterController, timeBounds, streamStatus, onRetryStream, telemetry],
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
