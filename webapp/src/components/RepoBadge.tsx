import { cx } from "../lib/cx";
import styles from "./RepoBadge.module.css";

export interface RepoBadgeProps {
  readonly repo: string;
  readonly onSelect?: (repo: string) => void;
  readonly className?: string;
}

export function RepoBadge({ repo, onSelect, className }: RepoBadgeProps) {
  if (onSelect !== undefined) {
    return (
      <button
        type="button"
        className={cx(styles["badge"], styles["interactive"], className)}
        onClick={() => onSelect(repo)}
      >
        {repo}
      </button>
    );
  }
  return <span className={cx(styles["badge"], className)}>{repo}</span>;
}
