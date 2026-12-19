import { useEffect, useState } from "react";
import { Link } from "react-router";
import { ExternalGitHubLink } from "../../components";
import {
  formatCompactUtc,
  formatRelativeTime,
  formatStageLabel,
} from "../../lib/format";
import {
  buildGitHubCommentUrl,
  buildGitHubRunUrl,
  EXTERNAL_LINK_ATTRS,
  isPositiveInteger,
  isValidRepoSlug,
} from "../../lib/githubLinks";
import { buildIssuePath } from "../../lib/routes";
import styles from "./FleetAgentCard.module.css";
import type { FleetAgentView } from "./fleetHelpers";

type Summary = NonNullable<FleetAgentView["escalation"]>;
const RESOLVED_WINDOW_MS = 15 * 60_000;

function useHandoffTime(
  timestamp: string | undefined | null,
  resolved: boolean,
) {
  const [now, setNow] = useState(() => Date.now());
  const start = Date.parse(timestamp ?? "");
  const expired = resolved && now - start >= RESOLVED_WINDOW_MS;
  useEffect(() => {
    if (!Number.isFinite(start) || expired) return undefined;
    // Align updates to the reported time, including the exact 15-minute cutoff.
    const age = Math.max(0, now - start);
    const unit = age < 60_000 ? 1000 : 60_000;
    const next = now + unit - (age % unit);
    const timer = setTimeout(
      () => setNow(Date.now()),
      Math.max(0, next - Date.now()),
    );
    return () => clearTimeout(timer);
  }, [start, expired, now]);
  return { now, expired };
}

function guidance(reason: Summary["reason_code"]): [string, string] {
  switch (reason) {
    case "implementation_blocked":
      return [
        "Implementation blocked",
        "Read the blocking reason on the issue. Supply the missing prerequisite or clarify conflicting requirements.",
      ];
    case "feedback_blocked":
      return [
        "Review feedback blocked",
        "Read the blocking reason and clarify the requested change in the PR review thread.",
      ];
    case "worktree_reconstruct_failed":
      return [
        "Could not recreate the PR worktree",
        "Inspect the checkout error. Restore the runner's ability to fetch the PR branch and create a local worktree.",
      ];
    case "git_push_failed":
      return [
        "Branch push failed",
        "Inspect the push error. Check the remote branch for changes and verify the runner's write access.",
      ];
    case "ci_failure_unknown":
      return [
        "Cause of CI failure unclear",
        "Compare logs from the failing checks with results on the default branch to determine whether the PR caused the failure.",
      ];
    case "max_ci_fix_attempts_exceeded":
      return [
        "CI repair attempts exhausted",
        "Inspect the failing checks and fix the failure before resuming automation.",
      ];
    case "max_review_failures_exceeded":
      return [
        "Peer review failed repeatedly",
        "Investigate the review failures on this PR head. Once fixed, clear needs-human and request a fresh review.",
      ];
    case "max_review_rounds_exceeded":
      return [
        "Review round limit reached",
        "Review the unresolved feedback with the author and agree on the remaining changes.",
      ];
    case "budget_exceeded":
      return [
        "Issue credit budget exceeded",
        "Compare cumulative AI spend with the issue limit. Review the remaining scope and budget before retrying.",
      ];
    case "needs_clarification":
      return [
        "Clarification needed",
        "Answer the readiness questions on the issue. When ready, remove needs-clarification and unassign yourself.",
      ];
    case "too_complex":
      return [
        "Issue needs a smaller scope",
        "Split or narrow the issue using the suggested subtasks. When ready, remove needs-clarification and unassign yourself.",
      ];
    case "already_resolved":
      return [
        "Work may already be complete",
        "Verify the evidence on the default branch. Close the issue if complete or clarify the remaining work.",
      ];
    case "conflict_unresolvable":
    case "max_sync_attempts_exceeded":
      return [
        reason === "conflict_unresolvable"
          ? "Merge conflict needs manual resolution"
          : "Branch sync attempts exhausted",
        "Merge the latest base branch into the PR branch and resolve any conflicts. Run local checks before pushing and verify CI on the new head.",
      ];
    default:
      return [
        "Escalation reason unavailable",
        "Read the escalation diagnostic on GitHub for details and next steps.",
      ];
  }
}

function diagnosticUrl(repo: string, summary: Summary): string | null {
  const comment = summary.diagnostic_comment;
  if (!comment) return null;
  const { target_kind, target_number, comment_id } = comment;
  if (
    (target_kind === "issue" && target_number === summary.issue_number) ||
    (target_kind === "pr" && target_number === summary.pr_number)
  ) {
    return buildGitHubCommentUrl(repo, target_kind, target_number, comment_id);
  }
  return null;
}

function runLinks(repo: string, checks: Summary["checks"]) {
  const links = new Map<string, string>();
  for (const check of checks ?? []) {
    if (check.check_kind !== "check_run") continue;
    const workflow = isPositiveInteger(check.workflow_run_id);
    const id = workflow ? check.workflow_run_id : check.check_id;
    if (!isPositiveInteger(id)) continue;
    const url = buildGitHubRunUrl(repo, workflow ? "workflow" : "check", id);
    if (url) links.set(url, `${workflow ? "Workflow run" : "Check"} #${id}`);
  }
  return links;
}

function workLabel(entry: FleetAgentView, summary: Summary): string {
  if (
    isPositiveInteger(summary.issue_number) &&
    isPositiveInteger(entry.issue_number)
  ) {
    return summary.issue_number === entry.issue_number
      ? "Current work"
      : "Previous work";
  }
  if (
    isPositiveInteger(summary.pr_number) &&
    isPositiveInteger(entry.pr_number)
  ) {
    return summary.pr_number === entry.pr_number
      ? "Current work"
      : "Previous work";
  }
  return "Affected work";
}

interface FleetEscalationProps {
  readonly entry: FleetAgentView;
  readonly summary: Summary;
}

export function FleetEscalation({ entry, summary }: FleetEscalationProps) {
  const outstanding = summary.state === "outstanding";
  const resolved = summary.state === "resolved";
  const timestamp = resolved ? summary.resolved_at : summary.occurred_at;
  const { now, expired } = useHandoffTime(timestamp, resolved);
  if (expired) return null;

  const { repo } = entry;
  const { issue_number: issue, pr_number: pr } = summary;
  const validRepo = isValidRepoSlug(repo);
  const assignee = summary.assigned_to?.trim().replace(/^@/, "");
  const [reason, nextStep] = guidance(summary.reason_code);
  const diagnostic = diagnosticUrl(repo, summary);
  const runs = runLinks(repo, summary.checks);

  return (
    <div
      role="note"
      aria-label="Escalation"
      className={styles["escalationCallout"]}
      data-state={summary.state}
    >
      <div>
        <strong>
          {outstanding
            ? "Needs attention"
            : resolved
              ? "Resolved"
              : "Status unknown"}
        </strong>
        {" · "}
        {timestamp && Number.isFinite(Date.parse(timestamp)) ? (
          <time dateTime={timestamp} title={formatCompactUtc(timestamp)}>
            {formatRelativeTime(timestamp, now)}
          </time>
        ) : (
          "Time unavailable"
        )}
        {" · "}
        {reason}
        {summary.stage ? ` · ${formatStageLabel(summary.stage)}` : null}
      </div>
      <div>
        {workLabel(entry, summary)}
        {isPositiveInteger(issue) ? (
          <>
            {" "}
            ·{" "}
            <ExternalGitHubLink target={{ kind: "issue", repo, number: issue }}>
              Issue #{issue} on GitHub
            </ExternalGitHubLink>
          </>
        ) : null}
        {isPositiveInteger(pr) ? (
          <>
            {" "}
            ·{" "}
            <ExternalGitHubLink target={{ kind: "pr", repo, number: pr }}>
              PR #{pr} on GitHub
            </ExternalGitHubLink>
          </>
        ) : null}
        {assignee ? ` · Assigned to @${assignee}` : null}
      </div>
      {!resolved ? (
        <div>
          <strong>Next step:</strong>{" "}
          {outstanding
            ? nextStep
            : "Check the diagnostic and current status on GitHub before acting."}
        </div>
      ) : null}
      <div className={styles["escalationLinks"]}>
        {diagnostic ? (
          <a href={diagnostic} {...EXTERNAL_LINK_ATTRS}>
            View escalation on GitHub
          </a>
        ) : null}
        {validRepo && isPositiveInteger(issue) ? (
          <Link to={buildIssuePath(issue, repo)}>Issue timeline</Link>
        ) : null}
        {Array.from(runs, ([url, label]) => (
          <a key={url} href={url} {...EXTERNAL_LINK_ATTRS}>
            {label}
          </a>
        ))}
      </div>
    </div>
  );
}
