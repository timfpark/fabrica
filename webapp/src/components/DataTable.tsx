import type { ReactNode } from "react";
import { cx } from "../lib/cx";
import styles from "./DataTable.module.css";

export interface DataTableProps {
  readonly caption?: string;
  readonly className?: string;
  readonly children: ReactNode;
}

export function DataTable({ caption, className, children }: DataTableProps) {
  return (
    <div className={cx(styles["wrapper"], className)}>
      <table className={styles["table"]}>
        {caption !== undefined ? (
          <caption className={styles["caption"]}>{caption}</caption>
        ) : null}
        {children}
      </table>
    </div>
  );
}

export const dataTableClasses = {
  numeric: styles["numeric"],
  mono: styles["mono"],
} as const;
