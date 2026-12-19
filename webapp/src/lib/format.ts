export function formatRelativeTime(
  isoTimestamp: string,
  nowMs: number = Date.now(),
): string {
  const parsed = Date.parse(isoTimestamp);
  if (Number.isNaN(parsed)) {
    return "unknown";
  }

  const diffMs = nowMs - parsed;
  if (diffMs < 0) {
    return "just now";
  }

  const seconds = Math.floor(diffMs / 1000);
  if (seconds < 5) {
    return "just now";
  }
  if (seconds < 60) {
    return `${seconds}s ago`;
  }

  const minutes = Math.floor(seconds / 60);
  if (minutes < 60) {
    return `${minutes}m ago`;
  }

  const hours = Math.floor(minutes / 60);
  if (hours < 24) {
    return `${hours}h ago`;
  }

  const days = Math.floor(hours / 24);
  return `${days}d ago`;
}

export function formatCompactUtc(isoTimestamp: string): string {
  const parsed = Date.parse(isoTimestamp);
  if (Number.isNaN(parsed)) {
    return isoTimestamp;
  }
  const iso = new Date(parsed).toISOString();
  return `${iso.slice(0, 10)} ${iso.slice(11, 19)} UTC`;
}

export function formatElapsedDuration(elapsedMs: number): string {
  if (!Number.isFinite(elapsedMs) || elapsedMs <= 0) {
    return "0s";
  }

  const totalSeconds = Math.floor(elapsedMs / 1000);
  if (totalSeconds < 60) {
    return `${totalSeconds}s`;
  }

  const minutes = Math.floor(totalSeconds / 60);
  const seconds = totalSeconds % 60;
  if (minutes < 60) {
    return `${minutes}m ${String(seconds).padStart(2, "0")}s`;
  }

  const hours = Math.floor(minutes / 60);
  const remainingMinutes = minutes % 60;
  if (hours < 24) {
    return `${hours}h ${String(remainingMinutes).padStart(2, "0")}m`;
  }

  const days = Math.floor(hours / 24);
  const remainingHours = hours % 24;
  return `${days}d ${String(remainingHours).padStart(2, "0")}h`;
}

export function formatDurationMs(
  durationMs: number | null | undefined,
): string {
  if (
    durationMs === null ||
    durationMs === undefined ||
    !Number.isFinite(durationMs) ||
    durationMs < 0
  ) {
    return "—";
  }

  if (durationMs === 0) {
    return "0ms";
  }

  if (durationMs < 1000) {
    return `${Math.round(durationMs)}ms`;
  }

  const totalSeconds = durationMs / 1000;
  if (totalSeconds < 60) {
    return `${totalSeconds.toFixed(1)}s`;
  }

  return formatElapsedDuration(durationMs);
}

export function formatPercent(
  ratio: number | null | undefined,
  decimals: number = 1,
): string {
  if (ratio === null || ratio === undefined || !Number.isFinite(ratio)) {
    return "—";
  }
  const clamped = Math.max(0, ratio);
  return `${(clamped * 100).toFixed(decimals)}%`;
}

export function formatLoopLabel(loopId: string): string {
  switch (loopId) {
    case "review_feedback":
      return "Review feedback";
    case "ci_fix":
      return "CI repair";
    case "conflict_resolution":
      return "Conflict resolution";
    case "local_check_retry":
      return "Local check retry";
    default:
      return loopId;
  }
}

const KNOWN_STAGE_LABELS: Readonly<Record<string, string>> = {
  selection: "Stage 1 · Selection",
  claiming: "Stage 1 · Claiming",
  readiness: "Stage 2 · Readiness",
  implementation: "Stage 3 · Implementation",
  review: "Stage 4 · Review",
  feedback: "Stage 5 · Feedback",
  ci_fix: "Stage 5 · CI Fix",
  conflict_resolution: "Stage 5 · Conflict Resolution",
  merge: "Stage 6 · Merge Gate",
  merge_gate: "Stage 6 · Merge Gate",
  followup: "Stage 7 · Follow-up",
  idle: "Idle",
  draining: "Draining",
};

export function formatStageLabel(
  stage: string | null | undefined,
  status?: string,
): string {
  if (stage !== undefined && stage !== null) {
    const trimmed = stage.trim();
    if (trimmed.length > 0) {
      const normalized = trimmed.toLowerCase();
      const known = KNOWN_STAGE_LABELS[normalized];
      if (known !== undefined) {
        return known;
      }
      return trimmed
        .split("_")
        .filter((part) => part.length > 0)
        .map((part) => part.charAt(0).toUpperCase() + part.slice(1))
        .join(" ");
    }
  }
  if (status === "idle") {
    return "Idle";
  }
  return "—";
}
