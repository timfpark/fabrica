import { renderHook } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { useCoalescedRefresh } from "./useCoalescedRefresh";

function setup(latencyMs = 0) {
  let calls = 0;
  const load = vi.fn<() => Promise<number>>(() => {
    const value = ++calls;
    return new Promise<number>((resolve) => {
      window.setTimeout(() => resolve(value), latencyMs);
    });
  });
  const onResult = vi.fn<(value: number, kind: string) => void>();
  const hook = renderHook(
    (scopeKey) =>
      useCoalescedRefresh({
        scopeKey,
        debounceMs: 100,
        maxWaitMs: 300,
        load,
        onResult,
      }),
    { initialProps: "a" },
  );
  return { ...hook, load, onResult };
}

describe("useCoalescedRefresh", () => {
  beforeEach(() => {
    vi.useFakeTimers();
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it("waits for the trailing edge of a burst and cancels its max wait", async () => {
    const { result, load } = setup();
    result.current.schedule();
    await vi.advanceTimersByTimeAsync(75);
    result.current.schedule();
    await vi.advanceTimersByTimeAsync(99);
    expect(load).not.toHaveBeenCalled();
    await vi.advanceTimersByTimeAsync(1);
    expect(load).toHaveBeenCalledTimes(1);
    await vi.advanceTimersByTimeAsync(300);
    expect(load).toHaveBeenCalledTimes(1);
  });

  it("bounds continuous traffic by max wait even across same-scope renders", async () => {
    const { result, load, rerender } = setup();
    for (let burst = 1; burst <= 2; burst += 1) {
      for (let frame = 0; frame < 4; frame += 1) {
        result.current.schedule();
        rerender("a");
        await vi.advanceTimersByTimeAsync(75);
      }
      expect(load).toHaveBeenCalledTimes(burst);
    }
    await vi.advanceTimersByTimeAsync(300);
    expect(load).toHaveBeenCalledTimes(2);
  });

  it("publishes a slow response before one follow-up absorbs all pending frames", async () => {
    const { result, load, onResult } = setup(500);
    void result.current.refresh();
    for (let i = 0; i < 5; i += 1) {
      result.current.schedule();
      await vi.advanceTimersByTimeAsync(90);
    }
    expect(load).toHaveBeenCalledTimes(1);
    await vi.advanceTimersByTimeAsync(50);
    expect(onResult).toHaveBeenCalledWith(1, "live");
    expect(load).toHaveBeenCalledTimes(2);
    expect(onResult.mock.invocationCallOrder[0]).toBeLessThan(
      load.mock.invocationCallOrder[1]!,
    );
    await vi.advanceTimersByTimeAsync(1_000);
    expect(onResult.mock.calls).toEqual([
      [1, "live"],
      [2, "live"],
    ]);
    expect(load).toHaveBeenCalledTimes(2);
  });

  it("lets a full reload replace live work and queues new live frames behind it", async () => {
    const { result, load, onResult } = setup(500);
    void result.current.refresh();
    result.current.schedule();
    await vi.advanceTimersByTimeAsync(100);
    void result.current.refresh("full");
    await vi.advanceTimersByTimeAsync(500);
    expect(onResult.mock.calls).toEqual([[2, "full"]]);
    expect(load).toHaveBeenCalledTimes(2);
    void result.current.refresh("full");
    result.current.schedule();
    await vi.advanceTimersByTimeAsync(1_000);
    expect(onResult.mock.calls).toEqual([
      [2, "full"],
      [3, "full"],
      [4, "live"],
    ]);
  });

  it("invalidates results, pending work and timers even when returning to a prior scope", async () => {
    const { result, rerender, load, onResult } = setup(500);
    void result.current.refresh();
    result.current.schedule();
    await vi.advanceTimersByTimeAsync(100);
    result.current.schedule();
    rerender("b");
    void result.current.refresh();
    rerender("a");
    void result.current.refresh();
    expect(load).toHaveBeenCalledTimes(3);
    await vi.advanceTimersByTimeAsync(1_000);
    expect(onResult.mock.calls).toEqual([[3, "live"]]);
    expect(load).toHaveBeenCalledTimes(3);
  });

  it("clears timers and drops a slow result and its follow-up on unmount", async () => {
    const { result, unmount, load, onResult } = setup(500);
    void result.current.refresh();
    result.current.schedule();
    await vi.advanceTimersByTimeAsync(100);
    result.current.schedule();
    unmount();
    expect(vi.getTimerCount()).toBe(1); // Only the transport remains.
    await vi.advanceTimersByTimeAsync(1_000);
    expect(load).toHaveBeenCalledTimes(1);
    expect(onResult).not.toHaveBeenCalled();
  });
});
