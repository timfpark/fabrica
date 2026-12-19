import { Link, useLocation } from "react-router";
import { cx } from "../lib/cx";
import { formatCompactUtc, formatRelativeTime } from "../lib/format";
import { buildTabHref, isNavTabActive, NAV_TABS } from "../lib/routes";
import { useShell } from "./ShellContext";
import type { StreamConnectionStatus } from "./ShellContext";
import styles from "./TopNavBar.module.css";

const STREAM_STATUS_META: Record<
  StreamConnectionStatus,
  {
    readonly label: string;
    readonly title: string;
    readonly className: string | undefined;
  }
> = {
  live: {
    label: "Live",
    title: "Connected to live SSE stream",
    className: styles["statusLive"],
  },
  reconnecting: {
    label: "Reconnecting",
    title: "Reconnecting to live SSE stream",
    className: styles["statusReconnecting"],
  },
  polling: {
    label: "Polling",
    title: "Polling (SSE unavailable)",
    className: styles["statusPolling"],
  },
  offline: {
    label: "Offline",
    title: "Telemetry API unreachable",
    className: styles["statusOffline"],
  },
};

export function TopNavBar() {
  const { pathname } = useLocation();
  const { searchParams, streamStatus, onRetryStream, telemetry } = useShell();

  const effectiveStreamStatus: StreamConnectionStatus =
    telemetry.healthError !== null ? "offline" : streamStatus;
  const streamMeta = STREAM_STATUS_META[effectiveStreamStatus];
  const backendLabel = telemetry.health?.storage_backend ?? null;
  const latestSyncAt = telemetry.staleness.latestSyncAt;

  const showRetry =
    onRetryStream !== undefined && effectiveStreamStatus !== "live";

  return (
    <header className={styles["bar"]}>
      <div className={styles["inner"]}>
        <div className={styles["left"]}>
          <Link
            to={buildTabHref("/", searchParams)}
            className={styles["brand"]}
          >
            <svg
              viewBox="0 0 20 20"
              className={styles["brandMark"]}
              aria-hidden="true"
            >
              <rect
                x="2.5"
                y="2.5"
                width="15"
                height="15"
                rx="3.5"
                strokeWidth="1.5"
                className={styles["brandStroke"]}
              />
              <rect
                x="6"
                y="6"
                width="3.5"
                height="8"
                rx="1"
                className={styles["brandFill"]}
              />
              <rect
                x="11"
                y="6"
                width="3.5"
                height="4.5"
                rx="1"
                className={styles["brandFill"]}
              />
            </svg>
            <span>Fabrica</span>
          </Link>

          <nav className={styles["nav"]} aria-label="Primary">
            {NAV_TABS.map((tab) => {
              const active = isNavTabActive(pathname, tab.to);
              return (
                <Link
                  key={tab.id}
                  to={buildTabHref(tab.to, searchParams)}
                  aria-current={active ? "page" : undefined}
                  className={cx(styles["tab"], active && styles["tabActive"])}
                >
                  {tab.label}
                </Link>
              );
            })}
          </nav>
        </div>

        <div className={styles["right"]}>
          <output
            className={cx(styles["statusCluster"], streamMeta.className)}
            aria-label="Live stream and telemetry sync status"
          >
            <span className={styles["statusDot"]} aria-hidden="true" />
            <span className={styles["statusLabel"]} title={streamMeta.title}>
              {streamMeta.label}
            </span>

            {backendLabel !== null ? (
              <>
                <span className={styles["divider"]} aria-hidden="true" />
                <span className={styles["meta"]} title="Storage backend">
                  {backendLabel}
                </span>
              </>
            ) : null}

            {latestSyncAt !== null ? (
              <>
                <span className={styles["divider"]} aria-hidden="true" />
                <span
                  className={styles["meta"]}
                  title={`Last GitHub sync: ${formatCompactUtc(latestSyncAt)}`}
                >
                  {`Synced ${formatRelativeTime(latestSyncAt)}`}
                </span>
              </>
            ) : null}

            {showRetry ? (
              <button
                type="button"
                className={styles["retryButton"]}
                onClick={onRetryStream}
              >
                Retry
              </button>
            ) : null}
          </output>
        </div>
      </div>
    </header>
  );
}
