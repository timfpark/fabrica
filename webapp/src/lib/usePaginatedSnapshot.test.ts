import { act, renderHook } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import type { StreamRefreshListener } from "../shell/ShellContext";
import type { TimeBounds } from "./filters";
import { usePaginatedSnapshot } from "./usePaginatedSnapshot";
import type { PageResult } from "./usePaginatedSnapshot";

const initial = { from: "2026-12-12T10:00:00Z", to: "2026-12-13T10:00:00Z" };
const rolling = { from: "2026-12-12T10:01:00Z", to: "2026-12-13T10:01:00Z" };
const failure = { notFound: false, errorMessage: "offline" };
const missing = { notFound: true, errorMessage: "HTTP 404" };

function setup(scope: string | null = "a") {
  const listeners = new Set<StreamRefreshListener>();
  const subscribeToRefresh = (listener: StreamRefreshListener) => {
    listeners.add(listener);
    return () => listeners.delete(listener);
  };
  const emit: StreamRefreshListener = (reason) => {
    act(() => listeners.forEach((listener) => listener(reason)));
  };
  const getTimeBounds = vi.fn<() => TimeBounds>(() => initial);
  const requests: Array<(page: PageResult<number[]>) => void> = [];
  const fetchPage = vi.fn<
    (bounds: TimeBounds, cursor: string | null) => Promise<PageResult<number[]>>
  >(() => new Promise((resolve) => requests.push(resolve)));
  const complete = async (index: number, page: PageResult<number[]>) => {
    await act(async () => {
      requests[index]!(page);
    });
  };
  const hook = renderHook(
    (scopeKey: string | null) =>
      usePaginatedSnapshot({
        scopeKey,
        getTimeBounds,
        subscribeToRefresh,
        fetchPage,
        append: (prev, page) => [...prev, ...page],
      }),
    { initialProps: scope },
  );
  return { ...hook, getTimeBounds, fetchPage, emit, complete };
}

describe("usePaginatedSnapshot", () => {
  it("loads only enabled scopes and ignores duplicate shell hydration and unmounted actions", async () => {
    const { result, rerender, unmount, fetchPage, emit, complete } =
      setup(null);
    emit("poll");
    expect(result.current.isLoading).toBe(false);
    expect(fetchPage).not.toHaveBeenCalled();
    rerender("a");
    emit("initial");
    emit("scope_change");
    expect(fetchPage).toHaveBeenCalledTimes(1);
    expect(result.current.isLoading).toBe(true);
    await complete(0, { data: [1], nextCursor: "a2" });
    const { loadMore } = result.current;
    unmount();
    emit("reconnect");
    loadMore();
    expect(fetchPage).toHaveBeenCalledTimes(1);
  });

  it("clears data, errors and pagination when switching scopes and ignores stale frames and requests", async () => {
    const { result, rerender, fetchPage, emit, complete } = setup();
    await complete(0, { data: [1], nextCursor: "a2" });
    act(result.current.loadMore);
    await complete(1, failure);
    expect(result.current.loadMoreError).toBe("offline");
    const old = result.current;
    emit("poll");
    rerender("b");
    expect(result.current).toMatchObject({
      data: null,
      nextCursor: null,
      snapshotBounds: null,
      isLoading: true,
      isLoadingMore: false,
      loadMoreError: null,
    });
    await complete(3, failure);
    expect(result.current.data).toBeNull();
    expect(result.current.errorMessage).toBe("offline");
    act(() => result.current.retry(false));
    expect(result.current.isLoading).toBe(true);
    await complete(4, { data: [2], nextCursor: "b2" });
    act(() => {
      old.updateData(() => [99]);
      old.loadMore();
    });
    expect(fetchPage).toHaveBeenCalledTimes(5);
    expect(result.current.data).toEqual([2]);
    act(result.current.loadMore);
    rerender("a");
    await complete(6, { data: [3], nextCursor: "new" });
    await complete(2, missing);
    await complete(5, { data: [4], nextCursor: "stale" });
    expect(result.current).toMatchObject({
      data: [3],
      nextCursor: "new",
      isLoadingMore: false,
      errorMessage: null,
    });
  });

  it("does not resurrect a previous snapshot on a quick round trip through a pending scope", async () => {
    const { result, rerender, complete } = setup();
    await complete(0, { data: [1], nextCursor: "a2" });
    rerender("b");
    rerender("a");
    expect(result.current.isLoading).toBe(true);
    await complete(2, failure);
    await complete(1, { data: [2], nextCursor: "b2" });
    expect(result.current).toMatchObject({
      data: null,
      nextCursor: null,
      snapshotBounds: null,
      errorMessage: "offline",
    });
  });

  it("uses fresh bounds for the newest refresh and rejects clicks from the superseded render", async () => {
    const { result, getTimeBounds, fetchPage, emit, complete } = setup();
    await complete(0, { data: [1], nextCursor: "old" });
    const oldClick = result.current.loadMore;
    emit("reconnect");
    getTimeBounds.mockReturnValue(rolling);
    emit("visibility_resume");
    expect(fetchPage).toHaveBeenLastCalledWith(rolling, null);
    await complete(2, { data: [2], nextCursor: "new" });
    await complete(1, missing);
    act(oldClick);
    expect(fetchPage).toHaveBeenCalledTimes(3);
    getTimeBounds.mockReturnValue(initial);
    act(result.current.loadMore);
    expect(fetchPage).toHaveBeenLastCalledWith(rolling, "new");
    await complete(3, { data: [3], nextCursor: null });
    expect(result.current.data).toEqual([2, 3]);
  });

  it("discards in-flight pagination when a poll replaces the snapshot, even with identical bounds and cursor", async () => {
    const { result, fetchPage, emit, complete } = setup();
    await complete(0, { data: [1], nextCursor: "same" });
    emit("poll");
    act(() => {
      result.current.loadMore();
      result.current.loadMore();
    });
    expect(fetchPage).toHaveBeenCalledTimes(3);
    expect(result.current.isLoadingMore).toBe(true);
    await complete(1, { data: [2], nextCursor: "same" });
    expect(result.current.isLoadingMore).toBe(false);
    act(result.current.loadMore);
    await complete(2, { data: [99], nextCursor: "stale" });
    expect(result.current).toMatchObject({
      data: [2],
      nextCursor: "same",
      isLoadingMore: true,
    });
    await complete(3, { data: [3], nextCursor: null });
    expect(result.current.data).toEqual([2, 3]);
  });

  it("preserves live merges and pinned pagination through a transient rolling poll failure", async () => {
    const { result, getTimeBounds, fetchPage, emit, complete } = setup();
    await complete(0, { data: [1], nextCursor: "page2" });
    getTimeBounds.mockReturnValue(rolling);
    emit("poll");
    expect(fetchPage).toHaveBeenLastCalledWith(rolling, null);
    act(result.current.loadMore);
    expect(fetchPage).toHaveBeenLastCalledWith(initial, "page2");
    await complete(1, failure);
    expect(result.current).toMatchObject({
      isLoadingMore: true,
      errorMessage: "offline",
      snapshotBounds: initial,
    });
    act(() => result.current.updateData((prev) => [0, ...prev]));
    await complete(2, { data: [2], nextCursor: "page3" });
    expect(result.current).toMatchObject({
      data: [0, 1, 2],
      isLoadingMore: false,
      errorMessage: "offline",
    });
    act(result.current.loadMore);
    expect(fetchPage).toHaveBeenLastCalledWith(initial, "page3");
  });

  it.each(["poll", "pagination"])(
    "clears the snapshot and bounds on same-scope %s 404",
    async (source) => {
      const { result, fetchPage, emit, complete } = setup();
      await complete(0, { data: [1], nextCursor: "page2" });
      const oldClick = result.current.loadMore;
      act(oldClick);
      if (source === "poll") {
        emit("poll");
        await complete(2, missing);
        await complete(1, { data: [2], nextCursor: "page3" });
      } else {
        await complete(1, missing);
      }
      act(() => {
        result.current.updateData(() => [99]);
        oldClick();
        result.current.loadMore();
      });
      expect(fetchPage).toHaveBeenCalledTimes(source === "poll" ? 3 : 2);
      expect(result.current).toMatchObject({
        data: null,
        nextCursor: null,
        snapshotBounds: null,
        isLoadingMore: false,
        errorMessage: "HTTP 404",
        loadMoreError: null,
      });
    },
  );
});
