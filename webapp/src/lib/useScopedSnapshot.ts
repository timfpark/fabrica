import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
} from "react";
import type { ShellContextValue } from "../shell/ShellContext";

export type SnapshotResult<T> =
  | { readonly data: T; readonly notFound: false; readonly errorMessage: null }
  | {
      readonly data: null;
      readonly notFound: boolean;
      readonly errorMessage: string;
    };

type SnapshotOptions<T> = {
  readonly scopeKey: string;
  readonly load: () => Promise<SnapshotResult<T>>;
  readonly networkErrorMessage: string;
  readonly onRetry?: () => void;
  readonly onResult?: (
    result: SnapshotResult<T>,
    kind: "initial" | "refresh",
  ) => void;
} & (
  | {
      readonly subscribeToRefresh: ShellContextValue["subscribeToRefresh"];
      readonly refreshKey?: never;
    }
  | {
      /** A parent advances several snapshots together without changing their scope. */
      readonly refreshKey: object;
      readonly subscribeToRefresh?: never;
    }
);

interface SnapshotState<T> {
  readonly scope: symbol;
  readonly data: T | null;
  readonly notFound: boolean;
  readonly errorMessage: string | null;
}

export function useScopedSnapshot<T>(options: SnapshotOptions<T>) {
  const { scopeKey, subscribeToRefresh, refreshKey } = options;
  // Returning to a previous key must not reactivate its snapshot or callbacks.
  const scope = useMemo(() => Symbol(scopeKey), [scopeKey]);
  const [state, setState] = useState<SnapshotState<T> | null>(null);
  const activeScope = useRef<symbol | null>(null);
  const optionsRef = useRef(options);
  const sequence = useRef(0);
  const lastLoadedScope = useRef<symbol | null>(null);

  useLayoutEffect(() => {
    optionsRef.current = options;
  });

  useLayoutEffect(() => {
    activeScope.current = scope;
    return () => {
      activeScope.current = null;
      sequence.current += 1;
    };
  }, [scope]);

  const isCurrent = useCallback(
    () =>
      activeScope.current === scope &&
      optionsRef.current.refreshKey === refreshKey,
    [scope, refreshKey],
  );

  const refresh = useCallback(async () => {
    if (!isCurrent()) return;

    const request = ++sequence.current;
    const kind = lastLoadedScope.current === scope ? "refresh" : "initial";
    lastLoadedScope.current = scope;
    const { load, networkErrorMessage, onResult } = optionsRef.current;
    let result: SnapshotResult<T>;
    try {
      result = await load();
    } catch {
      result = {
        data: null,
        notFound: false,
        errorMessage: networkErrorMessage,
      };
    }
    if (!isCurrent() || request !== sequence.current) return;

    setState((previous) => ({
      scope,
      data:
        result.data ??
        (!result.notFound && previous?.scope === scope ? previous.data : null),
      notFound: result.notFound,
      errorMessage: result.errorMessage,
    }));
    onResult?.(result, kind);
  }, [scope, isCurrent]);

  useEffect(() => {
    void refresh();
  }, [refresh]);

  useEffect(
    () =>
      subscribeToRefresh?.((reason) => {
        if (reason !== "initial" && reason !== "scope_change") void refresh();
      }),
    [subscribeToRefresh, refresh],
  );

  const retry = useCallback(() => {
    if (!isCurrent()) return;
    setState((previous) =>
      previous?.scope === scope && previous.data !== null
        ? { ...previous, errorMessage: null }
        : null,
    );
    void refresh();
    optionsRef.current.onRetry?.();
  }, [scope, refresh, isCurrent]);

  const mutateData = useCallback(
    (update: (data: T) => T) => {
      if (!isCurrent()) return;
      setState((previous) =>
        previous?.scope === scope && previous.data !== null
          ? { ...previous, data: update(previous.data) }
          : previous,
      );
    },
    [scope, isCurrent],
  );

  const current = state?.scope === scope ? state : null;
  return {
    data: current?.data ?? null,
    notFound: current?.notFound ?? false,
    errorMessage: current?.errorMessage ?? null,
    isLoading: current === null,
    refresh,
    retry,
    mutateData,
  };
}
