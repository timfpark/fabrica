import { act, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { formatElapsedDuration } from "./format";
import { useElapsedTimer } from "./useElapsedTimer";

function setDocumentVisibility(state: DocumentVisibilityState): void {
  Object.defineProperty(document, "visibilityState", {
    configurable: true,
    value: state,
  });
  document.dispatchEvent(new Event("visibilitychange"));
}

function ElapsedTimerProbe({
  stageStartedAt,
  enabled = true,
}: {
  readonly stageStartedAt: string | null | undefined;
  readonly enabled?: boolean;
}) {
  const { elapsedMs, formatted, isPaused } = useElapsedTimer(stageStartedAt, {
    enabled,
  });
  return (
    <output data-testid="elapsed-probe">
      {`${formatted ?? "none"}|${elapsedMs ?? "null"}|${isPaused ? "paused" : "running"}`}
    </output>
  );
}

describe("formatElapsedDuration", () => {
  it("formats seconds, minutes, hours, and days compactly", () => {
    expect(formatElapsedDuration(-100)).toBe("0s");
    expect(formatElapsedDuration(0)).toBe("0s");
    expect(formatElapsedDuration(45_999)).toBe("45s");
    expect(formatElapsedDuration(185_000)).toBe("3m 05s");
    expect(formatElapsedDuration(3_840_000)).toBe("1h 04m");
    expect(formatElapsedDuration(183_600_000)).toBe("2d 03h");
  });
});

describe("useElapsedTimer", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-12-13T00:05:00Z"));
    setDocumentVisibility("visible");
  });

  afterEach(() => {
    setDocumentVisibility("visible");
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  it("returns null values when stageStartedAt is absent or invalid", () => {
    const { rerender } = render(<ElapsedTimerProbe stageStartedAt={null} />);
    expect(screen.getByTestId("elapsed-probe")).toHaveTextContent(
      "none|null|running",
    );

    rerender(<ElapsedTimerProbe stageStartedAt="not-a-timestamp" />);
    expect(screen.getByTestId("elapsed-probe")).toHaveTextContent(
      "none|null|running",
    );
  });

  it("ticks every 1 second while visible, pauses when hidden, and catches up on focus", () => {
    render(<ElapsedTimerProbe stageStartedAt="2026-12-13T00:04:55Z" />);
    expect(screen.getByTestId("elapsed-probe")).toHaveTextContent(
      "5s|5000|running",
    );

    act(() => {
      vi.advanceTimersByTime(3_000);
    });
    expect(screen.getByTestId("elapsed-probe")).toHaveTextContent(
      "8s|8000|running",
    );

    // Hide tab: timer pauses and does not re-render on 1s ticks.
    act(() => {
      setDocumentVisibility("hidden");
    });
    expect(screen.getByTestId("elapsed-probe")).toHaveTextContent(
      "8s|8000|paused",
    );

    act(() => {
      vi.advanceTimersByTime(65_000);
    });
    expect(screen.getByTestId("elapsed-probe")).toHaveTextContent(
      "8s|8000|paused",
    );

    // Return to tab: elapsed immediately catches up (8s + 65s = 73s -> 1m 13s) and resumes ticking.
    act(() => {
      setDocumentVisibility("visible");
    });
    expect(screen.getByTestId("elapsed-probe")).toHaveTextContent(
      "1m 13s|73000|running",
    );

    act(() => {
      vi.advanceTimersByTime(2_000);
    });
    expect(screen.getByTestId("elapsed-probe")).toHaveTextContent(
      "1m 15s|75000|running",
    );
  });
});
