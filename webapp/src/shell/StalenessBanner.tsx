import { cx } from "../lib/cx";
import { formatRelativeTime } from "../lib/format";
import { useShell } from "./ShellContext";
import styles from "./StalenessBanner.module.css";

export function StalenessBanner() {
  const { telemetry } = useShell();
  const { staleness, refresh } = telemetry;

  if (!staleness.isStale) {
    return null;
  }

  const isDanger =
    staleness.healthError !== null ||
    staleness.healthDegraded ||
    staleness.offlineAgents.length > 0;

  const segments: string[] = [];

  if (staleness.healthError !== null) {
    segments.push(staleness.healthError);
  } else if (staleness.healthDegraded && telemetry.health !== null) {
    segments.push(`Telemetry health status: ${telemetry.health.status}`);
  }

  if (staleness.laggingRepos.length > 0) {
    const repoSummary = staleness.laggingRepos
      .map((entry) =>
        entry.lastSyncedAt !== null
          ? `${entry.repo} (last synced ${formatRelativeTime(entry.lastSyncedAt)})`
          : `${entry.repo} (never synced)`,
      )
      .join(", ");
    segments.push(`GitHub reconciliation lagging for ${repoSummary}`);
  }

  if (staleness.staleAgents.length > 0) {
    segments.push(
      `${staleness.staleAgents.length} stale ${staleness.staleAgents.length === 1 ? "agent" : "agents"}`,
    );
  }

  if (staleness.offlineAgents.length > 0) {
    segments.push(
      `${staleness.offlineAgents.length} offline ${staleness.offlineAgents.length === 1 ? "agent" : "agents"}`,
    );
  }

  return (
    <div
      role={isDanger ? "alert" : "status"}
      aria-live={isDanger ? "assertive" : "polite"}
      className={cx(styles["banner"], isDanger && styles["bannerDanger"])}
    >
      <div className={styles["inner"]}>
        <div className={styles["messages"]}>
          <span className={styles["lead"]}>Telemetry attention:</span>
          <span className={styles["detail"]}>{segments.join(" · ")}</span>
        </div>
        <button
          type="button"
          className={styles["refreshButton"]}
          onClick={refresh}
        >
          Refresh health
        </button>
      </div>
    </div>
  );
}
