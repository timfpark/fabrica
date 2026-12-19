import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
} from "react";
import type { ShellContextValue } from "../shell/ShellContext";
import type { TimeBounds } from "./filters";
import { useCoalescedRefresh } from "./useCoalescedRefresh";

export type PageResult<T> =
  | { readonly data: T; readonly nextCursor: string | null }
  | { readonly notFound: boolean; readonly errorMessage: string };

interface SnapshotOptions<T> extends Pick<
  ShellContextValue,
  "getTimeBounds" | "subscribeToRefresh"
> {
  readonly scopeKey: string | null;
  readonly fetchPage: (
    bounds: TimeBounds,
    cursor: string | null,
  ) => Promise<PageResult<T>>;
  readonly append: (previous: T, page: T) => T;
  readonly coalesceMs?: number;
}

interface Snapshot<T> {
  readonly key: string;
  readonly generation: number;
  readonly data: T | null;
  readonly nextCursor: string | null;
  readonly snapshotBounds: TimeBounds | null;
  readonly isLoadingMore: boolean;
  readonly errorMessage: string | null;
  readonly loadMoreError: string | null;
}

function errorSnapshot(key: string, errorMessage: string): Snapshot<never> {
  return {
    key,
    generation: 0,
    data: null,
    nextCursor: null,
    snapshotBounds: null,
    isLoadingMore: false,
    errorMessage,
    loadMoreError: null,
  };
}

export function usePaginatedSnapshot<T extends object>({
  scopeKey,
  getTimeBounds,
  subscribeToRefresh,
  fetchPage,
  append,
  coalesceMs,
}: SnapshotOptions<T>) {
  const [state, setState] = useState<Snapshot<T> | null>(null);
  const current = state?.key === scopeKey ? state : null;
  if (state !== current) {
    setState(null);
  }
  const activeScope = useRef<string | null>(null);
  // Invalidate old click handlers immediately, before React renders a replacement cursor.
  const generationRef = useRef(0);

  useLayoutEffect(() => {
    activeScope.current = scopeKey;
    return () => {
      activeScope.current = null;
      generationRef.current += 1;
    };
  }, [scopeKey]);

  const { refresh, schedule } = useCoalescedRefresh(
    scopeKey === null
      ? null
      : {
          scopeKey,
          debounceMs: coalesceMs ?? 0,
          maxWaitMs: coalesceMs ?? 0,
          load: async () => {
            const bounds = getTimeBounds();
            return { bounds, result: await fetchPage(bounds, null) };
          },
          onResult: ({ bounds, result }) => {
            if ("errorMessage" in result) {
              if (result.notFound) {
                generationRef.current += 1;
              }
              setState((prev) =>
                !result.notFound && prev?.key === scopeKey
                  ? { ...prev, errorMessage: result.errorMessage }
                  : errorSnapshot(scopeKey, result.errorMessage),
              );
              return;
            }
            setState({
              key: scopeKey,
              generation: ++generationRef.current,
              data: result.data,
              nextCursor: result.nextCursor,
              snapshotBounds: bounds,
              isLoadingMore: false,
              errorMessage: null,
              loadMoreError: null,
            });
          },
        },
  );

  const refreshKind = coalesceMs === undefined ? "full" : "live";
  useEffect(() => {
    if (scopeKey !== null) {
      void refresh("full");
    }
  }, [scopeKey, refresh]);

  useEffect(() => {
    if (scopeKey === null) {
      return undefined;
    }
    return subscribeToRefresh((reason) => {
      if (reason !== "initial" && reason !== "scope_change") {
        void refresh(refreshKind);
      }
    });
  }, [scopeKey, subscribeToRefresh, refresh, refreshKind]);

  const updateData = useCallback(
    (update: (data: T) => T) => {
      if (activeScope.current !== scopeKey) {
        return;
      }
      setState((prev) => {
        if (prev === null || prev.key !== scopeKey || prev.data === null) {
          return prev;
        }
        const data = update(prev.data);
        return data === prev.data ? prev : { ...prev, data };
      });
    },
    [scopeKey],
  );

  const loadMore = () => {
    if (
      current === null ||
      activeScope.current !== current.key ||
      current.generation !== generationRef.current ||
      current.isLoadingMore ||
      current.snapshotBounds === null ||
      !current.nextCursor
    ) {
      return;
    }
    const generation = ++generationRef.current;
    setState((prev) =>
      prev?.generation === current.generation
        ? { ...prev, generation, isLoadingMore: true, loadMoreError: null }
        : prev,
    );
    void fetchPage(current.snapshotBounds, current.nextCursor).then(
      (result) => {
        if (generationRef.current !== generation) {
          return;
        }
        if ("errorMessage" in result && result.notFound) {
          generationRef.current += 1;
          setState(errorSnapshot(current.key, result.errorMessage));
          return;
        }
        setState((prev) => {
          if (prev?.generation !== generation || prev.data === null) {
            return prev;
          }
          if ("errorMessage" in result) {
            return {
              ...prev,
              isLoadingMore: false,
              loadMoreError: result.errorMessage,
            };
          }
          return {
            ...prev,
            data: append(prev.data, result.data),
            nextCursor: result.nextCursor,
            isLoadingMore: false,
          };
        });
      },
    );
  };

  const retry = (keepData: boolean) => {
    if (scopeKey === null || activeScope.current !== scopeKey) {
      return;
    }
    setState((prev) =>
      keepData && prev?.key === scopeKey
        ? { ...prev, errorMessage: null }
        : null,
    );
    void refresh(refreshKind);
  };

  return {
    data: current?.data ?? null,
    nextCursor: current?.nextCursor ?? null,
    snapshotBounds: current?.snapshotBounds ?? null,
    isLoading: scopeKey !== null && current === null,
    isLoadingMore: current?.isLoadingMore ?? false,
    errorMessage: current?.errorMessage ?? null,
    loadMoreError: current?.loadMoreError ?? null,
    updateData,
    loadMore,
    retry,
    scheduleRefresh: schedule,
  };
}
