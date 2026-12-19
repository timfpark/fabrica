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

interface SnapshotOptions<T> {
  readonly scopeKey: string;
  readonly load: () => Promise<SnapshotResult<T>>;
  readonly networkErrorMessage: string;
  readonly subscribeToRefresh: ShellContextValue["subscribeToRefresh"];
  readonly onRetry: () => void;
}

interface SnapshotState<T> {
  readonly scope: symbol;
  readonly data: T | null;
  readonly notFound: boolean;
  readonly errorMessage: string | null;
}

export function useScopedSnapshot<T>(options: SnapshotOptions<T>) {
  const { scopeKey, subscribeToRefresh } = options;
  // Returning to a previous key must not reactivate its snapshot or callbacks.
  const scope = useMemo(() => Symbol(scopeKey), [scopeKey]);
  const [state, setState] = useState<SnapshotState<T> | null>(null);
  const activeScope = useRef<symbol | null>(null);
  const optionsRef = useRef(options);
  const sequence = useRef(0);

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

  const refresh = useCallback(async () => {
    if (activeScope.current !== scope) return;

    const request = ++sequence.current;
    const { load, networkErrorMessage } = optionsRef.current;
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
    if (activeScope.current !== scope || request !== sequence.current) return;

    setState((previous) => ({
      scope,
      data:
        result.data ??
        (!result.notFound && previous?.scope === scope ? previous.data : null),
      notFound: result.notFound,
      errorMessage: result.errorMessage,
    }));
  }, [scope]);

  useEffect(() => {
    void refresh();
  }, [refresh]);

  useEffect(
    () =>
      subscribeToRefresh((reason) => {
        if (reason !== "initial" && reason !== "scope_change") void refresh();
      }),
    [subscribeToRefresh, refresh],
  );

  const retry = useCallback(() => {
    if (activeScope.current !== scope) return;
    setState((previous) =>
      previous?.scope === scope && previous.data !== null
        ? { ...previous, errorMessage: null }
        : null,
    );
    void refresh();
    optionsRef.current.onRetry();
  }, [scope, refresh]);

  const mutateData = useCallback(
    (update: (data: T) => T) => {
      if (activeScope.current !== scope) return;
      setState((previous) =>
        previous?.scope === scope && previous.data !== null
          ? { ...previous, data: update(previous.data) }
          : previous,
      );
    },
    [scope],
  );

  const current = state?.scope === scope ? state : null;
  return {
    data: current?.data ?? null,
    notFound: current?.notFound ?? false,
    errorMessage: current?.errorMessage ?? null,
    isLoading: current === null,
    retry,
    mutateData,
  };
}
