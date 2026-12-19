import { useCallback, useEffect, useRef, useState } from "react";

interface TrendResult<T> {
  readonly data?: T;
  readonly response: Response;
}

// The caller keys the component by scope. Only snapshot bounds can change
// within that scope, so a failed refresh can retain the last good snapshot.
export function useTrendRead<T>(read: () => Promise<TrendResult<T>>) {
  const [state, setState] = useState<{
    data: T | null;
    error: string | null;
  }>({ data: null, error: null });
  const mounted = useRef(false);
  const sequence = useRef(0);
  const load = useCallback(() => {
    const request = ++sequence.current;
    const current = () => mounted.current && request === sequence.current;
    return read().then(
      ({ data, response }) => {
        if (!current()) return;
        if (data !== undefined) {
          setState({ data, error: null });
        } else {
          setState((previous) => ({
            data: response.status === 404 ? null : previous.data,
            error: `HTTP ${response.status}`,
          }));
        }
      },
      () => {
        if (current())
          setState((previous) => ({
            ...previous,
            error: "Unable to reach telemetry",
          }));
      },
    );
  }, [read]);

  useEffect(() => {
    mounted.current = true;
    void load();
    return () => {
      mounted.current = false;
      sequence.current += 1;
    };
  }, [load]);
  return { ...state, retry: load };
}
