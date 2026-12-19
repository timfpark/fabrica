import type { ReactNode } from "react";
import { cx } from "../lib/cx";
import styles from "./Panel.module.css";

export interface PanelProps {
  readonly title?: string;
  readonly subtitle?: string;
  readonly actions?: ReactNode;
  readonly flush?: boolean;
  readonly className?: string;
  readonly ariaLabel?: string;
  readonly children: ReactNode;
}

export function Panel({
  title,
  subtitle,
  actions,
  flush = false,
  className,
  ariaLabel,
  children,
}: PanelProps) {
  const hasHeader =
    title !== undefined || subtitle !== undefined || actions !== undefined;

  return (
    <section
      className={cx(styles["panel"], className)}
      aria-label={ariaLabel ?? title}
    >
      {hasHeader ? (
        <header className={styles["header"]}>
          <div className={styles["headingGroup"]}>
            {title !== undefined ? (
              <h2 className={styles["title"]}>{title}</h2>
            ) : null}
            {subtitle !== undefined ? (
              <p className={styles["subtitle"]}>{subtitle}</p>
            ) : null}
          </div>
          {actions !== undefined ? (
            <div className={styles["actions"]}>{actions}</div>
          ) : null}
        </header>
      ) : null}
      <div className={cx(styles["body"], flush && styles["bodyFlush"])}>
        {children}
      </div>
    </section>
  );
}
