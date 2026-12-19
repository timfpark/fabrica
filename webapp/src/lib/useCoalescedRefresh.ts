import { useCallback, useLayoutEffect, useRef } from "react";

type RefreshKind = "live" | "full";

interface RefreshOptions<T> {
  readonly scopeKey: string;
  readonly debounceMs: number;
  readonly maxWaitMs: number;
  readonly load: () => Promise<T>;
  readonly onResult: (result: T, kind: RefreshKind) => void;
}

interface RefreshState {
  sequence: number;
  inFlight: boolean;
  pending: boolean;
  debounceTimer: number | undefined;
  maxWaitTimer: number | undefined;
}

function clearTimers(state: RefreshState) {
  window.clearTimeout(state.debounceTimer);
  window.clearTimeout(state.maxWaitTimer);
  state.debounceTimer = undefined;
  state.maxWaitTimer = undefined;
}

/** Live refreshes share one pending slot. A full reload supersedes all prior work. */
export function useCoalescedRefresh<T>(options: RefreshOptions<T> | null) {
  const scopeKey = options?.scopeKey;
  const optionsRef = useRef(options);
  const stateRef = useRef<RefreshState>({
    sequence: 0,
    inFlight: false,
    pending: false,
    debounceTimer: undefined,
    maxWaitTimer: undefined,
  });

  useLayoutEffect(() => {
    optionsRef.current = options;
  });

  useLayoutEffect(() => {
    if (scopeKey === undefined) {
      return undefined;
    }
    const state = stateRef.current;
    return () => {
      optionsRef.current = null;
      state.sequence += 1;
      state.inFlight = false;
      state.pending = false;
      clearTimers(state);
    };
  }, [scopeKey]);

  const refresh = useCallback(
    async function run(kind: RefreshKind = "live"): Promise<void> {
      const target = optionsRef.current;
      if (target === null || target.scopeKey !== scopeKey) {
        return;
      }
      const state = stateRef.current;
      clearTimers(state);
      if (kind === "live" && state.inFlight) {
        state.pending = true;
        return;
      }

      state.pending = false;
      state.inFlight = true;
      const sequence = ++state.sequence;
      try {
        const result = await target.load();
        if (state.sequence === sequence) {
          target.onResult(result, kind);
        }
      } finally {
        if (state.sequence === sequence) {
          state.inFlight = false;
          if (state.pending) {
            void run();
          }
        }
      }
    },
    [scopeKey],
  );

  const schedule = useCallback(() => {
    const target = optionsRef.current;
    if (target === null || target.scopeKey !== scopeKey) {
      return;
    }
    const state = stateRef.current;
    const flush = () => void refresh();
    window.clearTimeout(state.debounceTimer);
    state.debounceTimer = window.setTimeout(flush, target.debounceMs);
    state.maxWaitTimer ??= window.setTimeout(flush, target.maxWaitMs);
  }, [refresh, scopeKey]);

  // A separate load may publish shared data only if this refresh stayed idle.
  const getIdleSequence = useCallback(() => {
    const state = stateRef.current;
    return state.inFlight ? null : state.sequence;
  }, []);

  return { refresh, schedule, getIdleSequence };
}
