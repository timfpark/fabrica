import type { components } from "../api/client";
import { cx } from "../lib/cx";
import styles from "./StatusPill.module.css";

export type FleetAgentStatus = components["schemas"]["FleetAgentStatus"];

const STATUS_LABELS: Record<FleetAgentStatus, string> = {
  active: "Active",
  idle: "Idle",
  stale: "Stale",
  offline: "Offline",
  unmonitored: "Unmonitored",
};

export interface StatusPillProps {
  readonly status: FleetAgentStatus;
  readonly label?: string;
  readonly className?: string;
}

function StatusIcon({ status }: { readonly status: FleetAgentStatus }) {
  switch (status) {
    case "active":
      return (
        <svg
          className={styles["icon"]}
          viewBox="0 0 12 12"
          aria-hidden="true"
          focusable="false"
        >
          <circle cx="6" cy="6" r="4" className={styles["iconFill"]} />
        </svg>
      );
    case "idle":
      return (
        <svg
          className={styles["icon"]}
          viewBox="0 0 12 12"
          aria-hidden="true"
          focusable="false"
        >
          <rect
            x="3"
            y="2.5"
            width="2"
            height="7"
            rx="0.75"
            className={styles["iconFill"]}
          />
          <rect
            x="7"
            y="2.5"
            width="2"
            height="7"
            rx="0.75"
            className={styles["iconFill"]}
          />
        </svg>
      );
    case "stale":
      return (
        <svg
          className={styles["icon"]}
          viewBox="0 0 12 12"
          aria-hidden="true"
          focusable="false"
        >
          <path d="M6 1.5L11 10.25H1L6 1.5Z" className={styles["iconStroke"]} />
          <line
            x1="6"
            y1="4.75"
            x2="6"
            y2="7.25"
            className={styles["iconStroke"]}
          />
          <circle cx="6" cy="8.75" r="0.6" className={styles["iconFill"]} />
        </svg>
      );
    case "offline":
      return (
        <svg
          className={styles["icon"]}
          viewBox="0 0 12 12"
          aria-hidden="true"
          focusable="false"
        >
          <circle cx="6" cy="6" r="4.5" className={styles["iconStroke"]} />
          <line x1="4" y1="4" x2="8" y2="8" className={styles["iconStroke"]} />
          <line x1="8" y1="4" x2="4" y2="8" className={styles["iconStroke"]} />
        </svg>
      );
    case "unmonitored":
    default:
      return (
        <svg
          className={styles["icon"]}
          viewBox="0 0 12 12"
          aria-hidden="true"
          focusable="false"
        >
          <circle
            cx="6"
            cy="6"
            r="4.25"
            strokeDasharray="2 1.75"
            className={styles["iconStroke"]}
          />
        </svg>
      );
  }
}

export function StatusPill({ status, label, className }: StatusPillProps) {
  return (
    <span className={cx(styles["pill"], styles[status], className)}>
      <StatusIcon status={status} />
      <span>{label ?? STATUS_LABELS[status]}</span>
    </span>
  );
}
