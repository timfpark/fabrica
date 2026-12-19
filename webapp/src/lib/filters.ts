import { useCallback, useMemo } from "react";
import { useSearchParams } from "react-router";
import { isValidRepoSlug } from "./githubLinks";

export type TimeWindowPreset = "24h" | "7d" | "30d" | "90d" | "custom";

export const DEFAULT_TIME_WINDOW: Exclude<TimeWindowPreset, "custom"> = "24h";

export const TIME_WINDOW_PRESETS: ReadonlyArray<{
  readonly value: Exclude<TimeWindowPreset, "custom">;
  readonly label: string;
  readonly durationMs: number;
}> = [
  { value: "24h", label: "24h", durationMs: 24 * 60 * 60 * 1000 },
  { value: "7d", label: "7d", durationMs: 7 * 24 * 60 * 60 * 1000 },
  { value: "30d", label: "30d", durationMs: 30 * 24 * 60 * 60 * 1000 },
  { value: "90d", label: "90d", durationMs: 90 * 24 * 60 * 60 * 1000 },
];

const RFC3339_PATTERN =
  /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d{1,9})?(?:Z|[+-]\d{2}:\d{2})$/;

export interface FilterState {
  readonly repo: string | null;
  readonly agent: string | null;
  readonly window: TimeWindowPreset;
  readonly from: string | null;
  readonly to: string | null;
}

export interface TimeBounds {
  readonly from: string;
  readonly to: string;
}

export function isValidRfc3339(value: string): boolean {
  if (!RFC3339_PATTERN.test(value)) {
    return false;
  }
  return !Number.isNaN(Date.parse(value));
}

function isPresetWindow(
  value: string | null,
): value is Exclude<TimeWindowPreset, "custom"> {
  return TIME_WINDOW_PRESETS.some((preset) => preset.value === value);
}

export function parseFilterState(searchParams: URLSearchParams): FilterState {
  const rawRepo = searchParams.get("repo")?.trim() ?? "";
  const repo = rawRepo.length > 0 && isValidRepoSlug(rawRepo) ? rawRepo : null;

  const rawAgent = searchParams.get("agent")?.trim() ?? "";
  const agent = rawAgent.length > 0 ? rawAgent : null;

  const rawFrom = searchParams.get("from")?.trim() ?? "";
  const rawTo = searchParams.get("to")?.trim() ?? "";
  const rawWindow = searchParams.get("window")?.trim() ?? null;

  const validFrom = isValidRfc3339(rawFrom) ? rawFrom : null;
  const validTo = isValidRfc3339(rawTo) ? rawTo : null;

  if (
    validFrom !== null &&
    validTo !== null &&
    Date.parse(validFrom) <= Date.parse(validTo)
  ) {
    return {
      repo,
      agent,
      window: "custom",
      from: validFrom,
      to: validTo,
    };
  }

  const windowPreset: Exclude<TimeWindowPreset, "custom"> = isPresetWindow(
    rawWindow,
  )
    ? rawWindow
    : DEFAULT_TIME_WINDOW;

  return {
    repo,
    agent,
    window: windowPreset,
    from: null,
    to: null,
  };
}

export function serializeFilterState(
  state: FilterState,
  baseParams?: URLSearchParams,
): URLSearchParams {
  const next = new URLSearchParams(baseParams);

  if (state.repo !== null && isValidRepoSlug(state.repo)) {
    next.set("repo", state.repo);
  } else {
    next.delete("repo");
  }

  if (state.agent !== null && state.agent.trim().length > 0) {
    next.set("agent", state.agent.trim());
  } else {
    next.delete("agent");
  }

  if (
    state.window === "custom" &&
    state.from !== null &&
    state.to !== null &&
    isValidRfc3339(state.from) &&
    isValidRfc3339(state.to) &&
    Date.parse(state.from) <= Date.parse(state.to)
  ) {
    next.delete("window");
    next.set("from", state.from);
    next.set("to", state.to);
  } else {
    next.delete("from");
    next.delete("to");
    const preset =
      state.window === "custom" ? DEFAULT_TIME_WINDOW : state.window;
    if (preset === DEFAULT_TIME_WINDOW) {
      next.delete("window");
    } else {
      next.set("window", preset);
    }
  }

  return next;
}

export function resolveTimeBounds(
  state: Pick<FilterState, "window" | "from" | "to">,
  now: Date = new Date(),
): TimeBounds {
  if (
    state.window === "custom" &&
    state.from !== null &&
    state.to !== null &&
    isValidRfc3339(state.from) &&
    isValidRfc3339(state.to) &&
    Date.parse(state.from) <= Date.parse(state.to)
  ) {
    return { from: state.from, to: state.to };
  }

  const preset =
    TIME_WINDOW_PRESETS.find((item) => item.value === state.window) ??
    TIME_WINDOW_PRESETS[0];
  const durationMs = preset?.durationMs ?? 24 * 60 * 60 * 1000;
  const toDate = now;
  const fromDate = new Date(toDate.getTime() - durationMs);
  return {
    from: fromDate.toISOString(),
    to: toDate.toISOString(),
  };
}

export interface FilterController {
  readonly filters: FilterState;
  readonly searchParams: URLSearchParams;
  readonly setRepo: (repo: string | null) => void;
  readonly setAgent: (agent: string | null) => void;
  readonly setWindowPreset: (
    preset: Exclude<TimeWindowPreset, "custom">,
  ) => void;
  readonly setCustomRange: (from: string, to: string) => boolean;
}

export function useFilterState(): FilterController {
  const [searchParams, setSearchParams] = useSearchParams();

  const filters = useMemo(() => parseFilterState(searchParams), [searchParams]);

  const setRepo = useCallback(
    (repo: string | null) => {
      setSearchParams(
        (prev) => {
          const current = parseFilterState(prev);
          return serializeFilterState({ ...current, repo }, prev);
        },
        { replace: false },
      );
    },
    [setSearchParams],
  );

  const setAgent = useCallback(
    (agent: string | null) => {
      setSearchParams(
        (prev) => {
          const current = parseFilterState(prev);
          return serializeFilterState({ ...current, agent }, prev);
        },
        { replace: false },
      );
    },
    [setSearchParams],
  );

  const setWindowPreset = useCallback(
    (preset: Exclude<TimeWindowPreset, "custom">) => {
      setSearchParams(
        (prev) => {
          const current = parseFilterState(prev);
          return serializeFilterState(
            { ...current, window: preset, from: null, to: null },
            prev,
          );
        },
        { replace: false },
      );
    },
    [setSearchParams],
  );

  const setCustomRange = useCallback(
    (from: string, to: string): boolean => {
      const trimmedFrom = from.trim();
      const trimmedTo = to.trim();
      if (
        !isValidRfc3339(trimmedFrom) ||
        !isValidRfc3339(trimmedTo) ||
        Date.parse(trimmedFrom) > Date.parse(trimmedTo)
      ) {
        return false;
      }
      setSearchParams(
        (prev) => {
          const current = parseFilterState(prev);
          return serializeFilterState(
            {
              ...current,
              window: "custom",
              from: trimmedFrom,
              to: trimmedTo,
            },
            prev,
          );
        },
        { replace: false },
      );
      return true;
    },
    [setSearchParams],
  );

  return {
    filters,
    searchParams,
    setRepo,
    setAgent,
    setWindowPreset,
    setCustomRange,
  };
}
