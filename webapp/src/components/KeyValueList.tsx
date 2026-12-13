import type { ReactNode } from "react";
import { cx } from "../lib/cx";
import styles from "./KeyValueList.module.css";

export interface KeyValueItem {
  readonly label: string;
  readonly value: ReactNode;
  readonly mono?: boolean;
}

export interface KeyValueListProps {
  readonly items: ReadonlyArray<KeyValueItem>;
  readonly layout?: "grid" | "stacked";
  readonly className?: string;
}

export function KeyValueList({
  items,
  layout = "grid",
  className,
}: KeyValueListProps) {
  return (
    <dl
      className={cx(
        styles["list"],
        layout === "stacked" && styles["listStacked"],
        className,
      )}
    >
      {items.map((item) => (
        <div key={item.label} className={styles["item"]}>
          <dt className={styles["label"]}>{item.label}</dt>
          <dd className={cx(styles["value"], item.mono && styles["mono"])}>
            {item.value}
          </dd>
        </div>
      ))}
    </dl>
  );
}
