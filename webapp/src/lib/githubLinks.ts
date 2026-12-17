const GITHUB_ORIGIN = "https://github.com";

export const REPO_SLUG_PATTERN = /^[A-Za-z0-9._-]+\/[A-Za-z0-9._-]+$/;

export const EXTERNAL_LINK_ATTRS = {
  target: "_blank",
  rel: "noopener noreferrer",
} as const;

export function isValidRepoSlug(repo: string): boolean {
  if (!REPO_SLUG_PATTERN.test(repo)) {
    return false;
  }
  const [owner, name] = repo.split("/");
  if (
    owner === undefined ||
    name === undefined ||
    owner === "." ||
    owner === ".." ||
    name === "." ||
    name === ".."
  ) {
    return false;
  }
  return true;
}

export function isPositiveInteger(
  value: number | null | undefined,
): value is number {
  return typeof value === "number" && Number.isSafeInteger(value) && value > 0;
}

export function buildGitHubRepoUrl(repo: string): string | null {
  if (!isValidRepoSlug(repo)) {
    return null;
  }
  return `${GITHUB_ORIGIN}/${repo}`;
}

export function buildGitHubIssueUrl(
  repo: string,
  issueNumber: number,
): string | null {
  if (!isValidRepoSlug(repo) || !isPositiveInteger(issueNumber)) {
    return null;
  }
  return `${GITHUB_ORIGIN}/${repo}/issues/${issueNumber}`;
}

export function buildGitHubPullRequestUrl(
  repo: string,
  prNumber: number,
): string | null {
  if (!isValidRepoSlug(repo) || !isPositiveInteger(prNumber)) {
    return null;
  }
  return `${GITHUB_ORIGIN}/${repo}/pull/${prNumber}`;
}

export function buildGitHubCommentUrl(
  repo: string,
  kind: "issue" | "pr",
  number: number,
  commentId: number,
): string | null {
  const thread =
    kind === "issue"
      ? buildGitHubIssueUrl(repo, number)
      : buildGitHubPullRequestUrl(repo, number);
  return thread !== null && isPositiveInteger(commentId)
    ? `${thread}#issuecomment-${commentId}`
    : null;
}

export function buildGitHubRunUrl(
  repo: string,
  kind: "workflow" | "check",
  id: number,
): string | null {
  const base = buildGitHubRepoUrl(repo);
  if (base === null || !isPositiveInteger(id)) {
    return null;
  }
  return `${base}/${kind === "workflow" ? "actions/runs" : "runs"}/${id}`;
}
