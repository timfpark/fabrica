import { useRef } from "react";
import { Link } from "react-router";
import { ExternalGitHubLink, RepoBadge, StatusPill } from "../../components";
import {
  formatCompactUtc,
  formatElapsedDuration,
  formatRelativeTime,
} from "../../lib/format";
import { isPositiveInteger } from "../../lib/githubLinks";
import { buildAgentPath, buildIssuePath } from "../../lib/routes";
import { useElapsedTimer } from "../../lib/useElapsedTimer";
import styles from "./FleetAgentCard.module.css";
import { FleetEscalation } from "./FleetEscalation";
import {
  formatHostProfile,
  formatStageLabel,
  truncateError,
} from "./fleetHelpers";
import type { FleetAgentView } from "./fleetHelpers";
import { OutstandingHandoffs } from "./OutstandingHandoffs";

export interface FleetAgentCardProps {
  readonly entry: FleetAgentView;
  readonly showRepoBadge: boolean;
  readonly searchParams: URLSearchParams;
  readonly onSelectRepo: (repo: string) => void;
}

function RevisionNotice({ entry }: { readonly entry: FleetAgentView }) {
  const revision = entry.revision;
  const { elapsedMs } = useElapsedTimer(entry.revision_valid_until);
  const fresh = elapsedMs === 0 && revision?.observation && revision.build_sha;
  const status = fresh ? entry.revision_status : "unknown";
  let message;
  if (revision?.mode === "pinned") {
    message =
      "Pinned build. Automatic updates are off; deploy a new build manually.";
  } else if (status === "stale") {
    message =
      "Stale build. Check the update supervisor and rebuild from the default branch at a safe boundary.";
  } else if (status === "pending") {
    message =
      "Restart pending. Let the runner drain and verify the new build after restart.";
  } else if (status === "mismatch") {
    message =
      "Build differs. Wait for another successful update check before intervening.";
  } else if (status === "current") {
    message = "Build matches the last observed default branch.";
  } else if (!revision?.build_sha) {
    message =
      "Revision unknown. Verify the deployed binary with fabrica version --json.";
  } else if (!revision.observation) {
    message =
      "Revision unknown. Waiting for a successful update check at a safe boundary.";
  } else {
    message =
      "Revision unknown. Evidence expired or incomplete; check the next update fetch.";
  }
  return (
    <output
      className={styles["revisionNotice"]}
      aria-label="Runner revision"
      data-status={status}
    >
      {message}
    </output>
  );
}

export function FleetAgentCard({
  entry,
  showRepoBadge,
  searchParams,
  onSelectRepo,
}: FleetAgentCardProps) {
  const agentLink = useRef<HTMLAnchorElement>(null);
  const outstanding =
    entry.outstanding_escalation_count ??
    (entry.escalation?.state === "outstanding" ? 1 : 0);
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

  const issueNumber = isPositiveInteger(entry.issue_number)
    ? entry.issue_number
    : null;
  const prNumber = isPositiveInteger(entry.pr_number) ? entry.pr_number : null;

  const trimmedError = entry.last_error?.trim() ?? "";
  const hasError = trimmedError.length > 0;
  const observation = entry.revision?.observation;

  return (
    <article
      className={styles["card"]}
      aria-label={`${entry.agent} on ${entry.repo}`}
    >
      <header className={styles["header"]}>
        <div className={styles["identity"]}>
          <Link
            ref={agentLink}
            to={buildAgentPath(entry.agent, searchParams)}
            className={styles["agentLink"]}
          >
            {entry.agent}
          </Link>
          {showRepoBadge ? (
            <RepoBadge repo={entry.repo} onSelect={onSelectRepo} />
          ) : null}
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
          <dt className={styles["label"]}>Active issues</dt>
          <dd className={styles["valueMono"]}>{entry.active_issue_count}</dd>
        </div>

        <div className={styles["item"]}>
          <dt className={styles["label"]}>Host profile</dt>
          <dd className={styles["valueMono"]}>
            {formatHostProfile(entry.host_profile)}
          </dd>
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

        <div className={styles["item"]}>
          <dt className={styles["label"]}>Runner / updates</dt>
          <dd className={styles["valueMono"]}>
            {entry.runner_version} / {entry.revision?.mode ?? "unknown"}
          </dd>
        </div>
        <div className={styles["item"]}>
          <dt className={styles["label"]}>Build SHA</dt>
          <dd className={styles["valueMono"]}>
            {entry.revision?.build_sha ?? "Unknown"}
          </dd>
        </div>
        <div className={styles["item"]}>
          <dt className={styles["label"]}>Default branch SHA</dt>
          <dd className={styles["valueMono"]}>
            {observation?.default_branch_sha ?? "Unknown"}
          </dd>
        </div>
        <div className={styles["item"]}>
          <dt className={styles["label"]}>Branch observed</dt>
          <dd className={styles["valueMono"]}>
            {observation ? (
              <time dateTime={observation.observed_at}>
                {formatCompactUtc(observation.observed_at)}
              </time>
            ) : (
              "Unknown"
            )}
          </dd>
        </div>
      </dl>

      <RevisionNotice entry={entry} />

      {hasError ? (
        <div className={styles["errorCallout"]} role="note">
          <span className={styles["calloutLabel"]}>Last error</span>
          <p className={styles["calloutText"]} title={trimmedError}>
            {truncateError(trimmedError)}
          </p>
        </div>
      ) : null}

      {entry.escalation ? (
        <FleetEscalation
          key={entry.escalation.resolved_at ?? entry.escalation.occurred_at}
          entry={entry}
          summary={entry.escalation}
        />
      ) : null}
      {outstanding > 0 ? (
        <OutstandingHandoffs
          key={JSON.stringify([
            entry.repo,
            entry.agent,
            searchParams.toString(),
          ])}
          entry={entry}
          count={outstanding}
          agentLink={agentLink}
          searchParams={searchParams}
        />
      ) : null}
    </article>
  );
}
