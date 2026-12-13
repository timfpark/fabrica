import { Link, useParams } from "react-router";
import {
  ExternalGitHubLink,
  KeyValueList,
  Panel,
  RepoBadge,
  StateNotice,
} from "../components";
import { buildAgentPath, buildTabHref } from "../lib/routes";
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

export function FleetPage() {
  return (
    <ViewPlaceholder
      heading="Live Agent Fleet"
      description="Real-time per-(repo, agent) liveness, active stages, and live event tail."
      endpointHint="GET /v1/fleet/agents"
    />
  );
}

export function AgentsPage() {
  const { searchParams, telemetry } = useShell();

  return (
    <div className={styles["page"]}>
      <ViewPlaceholder
        heading="Agents"
        description="Cross-repository agent roster, liveness roll-ups, and throughput."
        endpointHint="GET /v1/agents"
      />
      {telemetry.availableAgents.length > 0 ? (
        <Panel
          title="Observed agents"
          subtitle="Select an agent identity to open its percent-encoded drill-down route"
        >
          <div className={styles["linkList"]}>
            {telemetry.availableAgents.map((agent) => (
              <Link
                key={agent}
                to={buildAgentPath(agent, searchParams)}
                className={styles["inlineLink"]}
              >
                {agent}
              </Link>
            ))}
          </div>
        </Panel>
      ) : null}
    </div>
  );
}

export function AgentDetailPage() {
  const { agent = "" } = useParams();
  const { filters, searchParams } = useShell();

  return (
    <div className={styles["page"]}>
      <header className={styles["header"]}>
        <div>
          <h1 className={styles["title"]}>{agent || "Agent detail"}</h1>
          <p className={styles["description"]}>
            Cross-repository live status, metrics, and work history for this
            agent identity.
          </p>
        </div>
        <Link
          to={buildTabHref("/agents", searchParams)}
          className={styles["inlineLink"]}
        >
          Back to Agents
        </Link>
      </header>

      <Panel title="Agent route context">
        <KeyValueList
          items={[
            { label: "Agent identity", value: agent || "Unknown", mono: true },
            {
              label: "Repository scope",
              value:
                filters.repo !== null ? (
                  <RepoBadge repo={filters.repo} />
                ) : (
                  "All repositories"
                ),
            },
            {
              label: "Data source",
              value: `GET /v1/agents/${encodeURIComponent(agent)}/activity`,
              mono: true,
            },
          ]}
        />
      </Panel>
    </div>
  );
}

export function KpisPage() {
  return (
    <ViewPlaceholder
      heading="Engineering KPIs & Baselines"
      description="Throughput, Lead/Cycle Time phase breakdown, review effectiveness, and command/CI baselines."
      endpointHint="GET /v1/kpis/summary"
    />
  );
}

export function IssuesPage() {
  return (
    <ViewPlaceholder
      heading="Issues"
      description="Paginated issue lifecycles across repositories with status and role slicing."
      endpointHint="GET /v1/issues"
    />
  );
}

export function IssueDetailPage() {
  const { issueNumber = "" } = useParams();
  const { filters, searchParams } = useShell();

  const parsedNumber = /^\d+$/.test(issueNumber) ? Number(issueNumber) : NaN;
  const isValidNumber = Number.isSafeInteger(parsedNumber) && parsedNumber > 0;

  return (
    <div className={styles["page"]}>
      <header className={styles["header"]}>
        <div>
          <h1 className={styles["title"]}>
            {isValidNumber ? `Issue #${parsedNumber}` : "Issue trace"}
          </h1>
          <p className={styles["description"]}>
            Chronological runner stages, phase spans, and reconciled GitHub
            milestones.
          </p>
        </div>
        <Link
          to={buildTabHref("/issues", searchParams)}
          className={styles["inlineLink"]}
        >
          Back to Issues
        </Link>
      </header>

      <Panel title="Issue trace context">
        <KeyValueList
          items={[
            {
              label: "Issue",
              value: isValidNumber ? `#${parsedNumber}` : issueNumber,
              mono: true,
            },
            {
              label: "Repository",
              value:
                filters.repo !== null ? (
                  <RepoBadge repo={filters.repo} />
                ) : (
                  "Not specified"
                ),
            },
            {
              label: "GitHub",
              value:
                filters.repo !== null && isValidNumber ? (
                  <ExternalGitHubLink
                    target={{
                      kind: "issue",
                      repo: filters.repo,
                      number: parsedNumber,
                    }}
                  >
                    {`${filters.repo}#${parsedNumber}`}
                  </ExternalGitHubLink>
                ) : (
                  "Select a repository to open on GitHub"
                ),
            },
            {
              label: "Data source",
              value: isValidNumber
                ? `GET /v1/issues/${parsedNumber}/timeline`
                : "GET /v1/issues",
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
