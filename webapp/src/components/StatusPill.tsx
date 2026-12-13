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

export function StatusPill({ status, label, className }: StatusPillProps) {
  return (
    <span className={cx(styles["pill"], styles[status], className)}>
      <span className={styles["dot"]} aria-hidden="true" />
      <span>{label ?? STATUS_LABELS[status]}</span>
    </span>
  );
}
