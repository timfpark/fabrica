import { act, renderHook, waitFor } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import type { StreamRefreshListener } from "../shell/ShellContext";
import { useScopedSnapshot } from "./useScopedSnapshot";
import type { SnapshotResult } from "./useScopedSnapshot";

function setup() {
  const requests: {
    resolve: (result: SnapshotResult<number>) => void;
    reject: (error: Error) => void;
  }[] = [];
  const load = () =>
    new Promise<SnapshotResult<number>>((resolve, reject) => {
      requests.push({ resolve, reject });
    });
  const unsubscribe = vi.fn<() => void>();
  const subscribeToRefresh = vi.fn<
    (listener: StreamRefreshListener) => () => void
  >(() => unsubscribe);
  const onRetry = vi.fn<() => void>();
  const hook = renderHook(
    (scopeKey) =>
      useScopedSnapshot({
        scopeKey,
        load,
        networkErrorMessage: "Offline",
        subscribeToRefresh,
        onRetry,
      }),
    { initialProps: "a" },
  );
  const refresh = subscribeToRefresh.mock.calls[0]![0];
  return { ...hook, requests, refresh, unsubscribe, onRetry };
}

function success(data: number): SnapshotResult<number> {
  return { data, notFound: false, errorMessage: null };
}

const missing = { data: null, notFound: true, errorMessage: "HTTP 404" };

describe("useScopedSnapshot", () => {
  it("retains data across parent refreshes but rejects callbacks from earlier bounds", async () => {
    const onResult =
      vi.fn<
        (result: SnapshotResult<number>, kind: "initial" | "refresh") => void
      >();
    const load = vi
      .fn<() => Promise<SnapshotResult<number>>>()
      .mockResolvedValueOnce(success(1))
      .mockRejectedValueOnce(new Error("network"));
    const { result, rerender } = renderHook(
      (bounds) =>
        useScopedSnapshot({
          scopeKey: "day",
          refreshKey: bounds,
          load,
          networkErrorMessage: "Offline",
          onResult,
        }),
      { initialProps: { to: 1 } },
    );
    await waitFor(() => expect(result.current.data).toBe(1));
    const first = result.current;
    await act(async () => rerender({ to: 2 }));
    await act(async () => {
      first.retry();
      first.mutateData(() => 3);
      await first.refresh();
    });
    expect(result.current).toMatchObject({ data: 1, errorMessage: "Offline" });
    expect(load).toHaveBeenCalledTimes(2);
    expect(onResult.mock.calls).toEqual([
      [success(1), "initial"],
      [{ data: null, notFound: false, errorMessage: "Offline" }, "refresh"],
    ]);
  });

  it("ignores redundant hydration and superseded successes, HTTP errors and rejections", async () => {
    const { result, requests, refresh } = setup();
    refresh("initial");
    refresh("scope_change");
    expect(requests).toHaveLength(1);
    refresh("poll");
    refresh("reconnect");
    refresh("resync_required");
    await act(async () => requests[3]!.resolve(success(4)));
    await act(async () => {
      requests[2]!.resolve(missing);
      requests[1]!.reject(new Error("late"));
      requests[0]!.resolve(success(1));
    });
    expect(result.current).toMatchObject(success(4));
  });

  it("retries an initial error, retains live data on transient failure and clears it on 404", async () => {
    const { result, requests, refresh, onRetry } = setup();
    const increment = vi.fn<(value: number) => number>((value) => value + 1);
    act(() => result.current.mutateData(increment));
    await act(async () => requests[0]!.reject(new Error("network")));
    act(() => result.current.mutateData(increment));
    expect(result.current).toMatchObject({
      data: null,
      errorMessage: "Offline",
      isLoading: false,
      notFound: false,
    });
    expect(increment).not.toHaveBeenCalled();

    act(() => result.current.retry());
    expect(onRetry).toHaveBeenCalledOnce();
    expect(result.current).toMatchObject({
      isLoading: true,
      errorMessage: null,
    });
    await act(async () => requests[1]!.resolve(success(0)));
    refresh("poll");
    act(() => result.current.mutateData(increment));
    await act(async () => requests[2]!.reject(new Error("network")));
    expect(result.current).toMatchObject({ data: 1, errorMessage: "Offline" });
    act(() => result.current.retry());
    expect(result.current).toMatchObject({ ...success(1), isLoading: false });
    await act(async () => requests[3]!.resolve(missing));
    act(() => result.current.mutateData(increment));
    expect(result.current).toMatchObject(missing);
    expect(increment).toHaveBeenCalledOnce();
  });

  it("isolates results, retries and mutations even after returning to a previous key", async () => {
    const { result, requests, refresh, rerender, onRetry } = setup();
    await act(async () => requests[0]!.resolve(success(1)));
    const first = result.current;
    refresh("poll");
    rerender("b");
    expect(result.current).toMatchObject({ data: null, isLoading: true });
    rerender("a");
    expect(result.current).toMatchObject({ data: null, isLoading: true });
    await act(async () => requests[3]!.resolve(success(2)));
    await act(async () => {
      first.retry();
      first.mutateData(() => 3);
      refresh("poll");
      requests[1]!.resolve(success(4));
      requests[2]!.reject(new Error("late"));
    });
    expect(requests).toHaveLength(4);
    expect(onRetry).not.toHaveBeenCalled();
    expect(result.current).toMatchObject(success(2));
  });

  it("unsubscribes and invalidates in-flight work and callbacks on unmount", async () => {
    const { result, requests, unmount, refresh, unsubscribe, onRetry } =
      setup();
    const { retry, mutateData } = result.current;
    unmount();
    expect(unsubscribe).toHaveBeenCalledOnce();
    const update = vi.fn<() => number>(() => 2);
    await act(async () => {
      refresh("poll");
      retry();
      mutateData(update);
      requests[0]!.resolve(success(1));
    });
    expect(requests).toHaveLength(1);
    expect(onRetry).not.toHaveBeenCalled();
    expect(update).not.toHaveBeenCalled();
  });
});
