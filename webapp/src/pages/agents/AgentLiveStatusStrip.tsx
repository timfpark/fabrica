import { Link } from "react-router";
import { ExternalGitHubLink, RepoBadge, StatusPill } from "../../components";
import {
  formatCompactUtc,
  formatElapsedDuration,
  formatRelativeTime,
} from "../../lib/format";
import { isPositiveInteger } from "../../lib/githubLinks";
import { buildIssuePath } from "../../lib/routes";
import { useElapsedTimer } from "../../lib/useElapsedTimer";
import { formatStageLabel, truncateError } from "../fleet/fleetHelpers";
import type { FleetAgentView } from "./agentHelpers";
import styles from "./AgentLiveStatusStrip.module.css";

export interface AgentLiveStatusStripProps {
  readonly entry: FleetAgentView;
  readonly onSelectRepo: (repo: string) => void;
}

export function AgentLiveStatusStrip({
  entry,
  onSelectRepo,
}: AgentLiveStatusStripProps) {
  const shouldTick =
    (entry.status === "active" || entry.status === "stale") &&
    entry.stage_started_at !== undefined &&
    entry.stage_started_at !== null;

  const timer = useElapsedTimer(entry.stage_started_at, {
    enabled: shouldTick,
  });

  const elapsedDisplay =
    timer.formatted ??
    (entry.elapsed_stage_ms !== undefined && entry.elapsed_stage_ms !== null
      ? formatElapsedDuration(entry.elapsed_stage_ms)
      : "—");

  const issueNumber =
    entry.issue_number !== undefined &&
    entry.issue_number !== null &&
    isPositiveInteger(entry.issue_number)
      ? entry.issue_number
      : null;

  const prNumber =
    entry.pr_number !== undefined &&
    entry.pr_number !== null &&
    isPositiveInteger(entry.pr_number)
      ? entry.pr_number
      : null;

  const trimmedError = entry.last_error?.trim() ?? "";
  const hasError = trimmedError.length > 0;

  return (
    <article
      className={styles["strip"]}
      aria-label={`Live status for ${entry.agent} on ${entry.repo}`}
    >
      <header className={styles["header"]}>
        <div className={styles["repoGroup"]}>
          <RepoBadge repo={entry.repo} onSelect={onSelectRepo} />
          <span className={styles["runId"]}>{`run ${entry.run_id}`}</span>
        </div>
        <StatusPill status={entry.status} />
      </header>

      <dl className={styles["grid"]}>
        <div className={styles["item"]}>
          <dt className={styles["label"]}>Stage</dt>
          <dd className={styles["value"]}>
            {formatStageLabel(entry.stage, entry.status)}
          </dd>
        </div>

        <div className={styles["item"]}>
          <dt className={styles["label"]}>Elapsed</dt>
          <dd className={styles["valueMono"]} data-testid="elapsed-stage-timer">
            {elapsedDisplay}
          </dd>
        </div>

        <div className={styles["item"]}>
          <dt className={styles["label"]}>Active issue</dt>
          <dd className={styles["valueMono"]}>
            {issueNumber !== null ? (
              <Link
                to={buildIssuePath(issueNumber, entry.repo)}
                className={styles["issueLink"]}
              >
                {`#${issueNumber}`}
              </Link>
            ) : (
              "—"
            )}
          </dd>
        </div>

        <div className={styles["item"]}>
          <dt className={styles["label"]}>Active PR</dt>
          <dd className={styles["valueMono"]}>
            {prNumber !== null ? (
              <ExternalGitHubLink
                target={{
                  kind: "pr",
                  repo: entry.repo,
                  number: prNumber,
                }}
              />
            ) : (
              "—"
            )}
          </dd>
        </div>

        <div className={styles["item"]}>
          <dt className={styles["label"]}>Model</dt>
          <dd className={styles["valueMono"]}>{entry.model ?? "—"}</dd>
        </div>

        <div className={styles["item"]}>
          <dt className={styles["label"]}>Last seen</dt>
          <dd className={styles["valueMono"]}>
            <time
              dateTime={entry.last_seen_at}
              title={formatCompactUtc(entry.last_seen_at)}
            >
              {formatRelativeTime(entry.last_seen_at)}
            </time>
          </dd>
        </div>
      </dl>

      {hasError ? (
        <div className={styles["errorCallout"]} role="note">
          <span className={styles["calloutLabel"]}>Last error</span>
          <p className={styles["calloutText"]} title={trimmedError}>
            {truncateError(trimmedError)}
          </p>
        </div>
      ) : null}
    </article>
  );
}
