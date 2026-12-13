import { KeyValueList, Panel, RepoBadge, StateNotice } from "../components";
import { useShell } from "../shell/ShellContext";
import styles from "./PlaceholderPages.module.css";

interface ViewPlaceholderProps {
  readonly heading: string;
  readonly description: string;
  readonly endpointHint: string;
}

function ViewPlaceholder({
  heading,
  description,
  endpointHint,
}: ViewPlaceholderProps) {
  const { filters, timeBounds } = useShell();

  const windowDisplay =
    filters.window === "custom"
      ? `${timeBounds.from} -> ${timeBounds.to}`
      : filters.window;

  return (
    <div className={styles["page"]}>
      <header className={styles["header"]}>
        <div>
          <h1 className={styles["title"]}>{heading}</h1>
          <p className={styles["description"]}>{description}</p>
        </div>
      </header>

      <Panel
        title="Active scope"
        subtitle="URL-synchronized read-only query scope shared across dashboard views"
      >
        <KeyValueList
          items={[
            {
              label: "Repository",
              value:
                filters.repo !== null ? (
                  <RepoBadge repo={filters.repo} />
                ) : (
                  "All repositories"
                ),
            },
            {
              label: "Agent",
              value: filters.agent ?? "All agents",
              mono: filters.agent !== null,
            },
            {
              label: "Time window",
              value: windowDisplay,
              mono: true,
            },
            {
              label: "Data source",
              value: endpointHint,
              mono: true,
            },
          ]}
        />
      </Panel>
    </div>
  );
}

export function BacklogPage() {
  return (
    <ViewPlaceholder
      heading="Backlog & CONWIP"
      description="Read-only active CONWIP utilization, lock health, and backlog anomaly diagnostics."
      endpointHint="GET /v1/locks/health"
    />
  );
}

export function NotFoundPage() {
  return (
    <StateNotice
      kind="empty"
      title="View not found"
      description="The requested observability route does not exist. Select one of the navigation tabs above."
    />
  );
}
