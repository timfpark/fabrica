import { cx } from "../lib/cx";
import styles from "./StateNotice.module.css";

export interface StateNoticeProps {
  readonly kind: "loading" | "empty" | "error";
  readonly title: string;
  readonly description?: string;
  readonly onRetry?: () => void;
  readonly retryLabel?: string;
  readonly className?: string;
}

export function StateNotice({
  kind,
  title,
  description,
  onRetry,
  retryLabel = "Retry",
  className,
}: StateNoticeProps) {
  return (
    <div
      role={kind === "error" ? "alert" : "status"}
      aria-live={kind === "error" ? "assertive" : "polite"}
      className={cx(
        styles["notice"],
        kind === "error" && styles["error"],
        className,
      )}
    >
      <p className={styles["title"]}>{title}</p>
      {description !== undefined ? (
        <p className={styles["description"]}>{description}</p>
      ) : null}
      {onRetry !== undefined ? (
        <button
          type="button"
          className={styles["actionButton"]}
          onClick={onRetry}
        >
          {retryLabel}
        </button>
      ) : null}
    </div>
  );
}
