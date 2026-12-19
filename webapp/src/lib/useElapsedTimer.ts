import { useEffect, useMemo, useState } from "react";
import { formatElapsedDuration } from "./format";

export const DEFAULT_ELAPSED_TIMER_INTERVAL_MS = 1_000;

export interface ElapsedTimerResult {
  readonly elapsedMs: number | null;
  readonly formatted: string | null;
  readonly isPaused: boolean;
}

export interface UseElapsedTimerOptions {
  readonly intervalMs?: number;
  readonly enabled?: boolean;
}

function readIsHidden(): boolean {
  return (
    typeof document !== "undefined" && document.visibilityState === "hidden"
  );
}

/**
 * Reusable visibility-aware 1-second live elapsed-timer hook for active agent stages.
 * Computes elapsed duration from `stageStartedAt` (RFC 3339 timestamp), pauses ticking while
 * `document.visibilityState === "hidden"`, and immediately catches up when the tab returns.
 */
export function useElapsedTimer(
  stageStartedAt: string | null | undefined,
  options?: UseElapsedTimerOptions,
): ElapsedTimerResult {
  const intervalMs = options?.intervalMs ?? DEFAULT_ELAPSED_TIMER_INTERVAL_MS;
  const enabled = options?.enabled ?? true;

  const startMs = useMemo<number | null>(() => {
    if (stageStartedAt === undefined || stageStartedAt === null) {
      return null;
    }
    const trimmed = stageStartedAt.trim();
    if (trimmed.length === 0) {
      return null;
    }
    const parsed = Date.parse(trimmed);
    return Number.isNaN(parsed) ? null : parsed;
  }, [stageStartedAt]);

  const [nowMs, setNowMs] = useState<number>(() => Date.now());
  const [isPaused, setIsPaused] = useState<boolean>(() => readIsHidden());

  useEffect(() => {
    if (startMs === null || !enabled) {
      return undefined;
    }

    let timerId: ReturnType<typeof setInterval> | null = null;

    const clearTick = (): void => {
      if (timerId !== null) {
        clearInterval(timerId);
        timerId = null;
      }
    };

    const startTick = (): void => {
      clearTick();
      timerId = setInterval(() => {
        setNowMs(Date.now());
      }, intervalMs);
    };

    const syncVisibility = (): void => {
      const hidden = readIsHidden();
      setIsPaused(hidden);
      if (hidden) {
        clearTick();
      } else {
        setNowMs(Date.now());
        startTick();
      }
    };

    syncVisibility();

    if (typeof document !== "undefined") {
      document.addEventListener("visibilitychange", syncVisibility);
    }

    return () => {
      clearTick();
      if (typeof document !== "undefined") {
        document.removeEventListener("visibilitychange", syncVisibility);
      }
    };
  }, [startMs, enabled, intervalMs]);

  if (startMs === null || !enabled) {
    return {
      elapsedMs: null,
      formatted: null,
      isPaused,
    };
  }

  const elapsedMs = Math.max(0, nowMs - startMs);
  return {
    elapsedMs,
    formatted: formatElapsedDuration(elapsedMs),
    isPaused,
  };
}
