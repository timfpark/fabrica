import { isPositiveInteger, isValidRepoSlug } from "./githubLinks";

export interface NavTabDefinition {
  readonly id: "fleet" | "agents" | "kpis" | "issues";
  readonly label: string;
  readonly to: string;
  readonly supportsAgentFilter: boolean;
}

export const NAV_TABS: ReadonlyArray<NavTabDefinition> = [
  { id: "fleet", label: "Fleet", to: "/", supportsAgentFilter: true },
  { id: "agents", label: "Agents", to: "/agents", supportsAgentFilter: false },
  {
    id: "kpis",
    label: "Factory Metrics",
    to: "/kpis",
    supportsAgentFilter: true,
  },
  { id: "issues", label: "Issues", to: "/issues", supportsAgentFilter: true },
];

const AGENT_FILTER_ROUTES = new Set(["/", "/kpis", "/issues"]);

export function routeSupportsAgentFilter(pathname: string): boolean {
  return AGENT_FILTER_ROUTES.has(pathname);
}

export function isNavTabActive(pathname: string, tabPath: string): boolean {
  if (tabPath === "/") {
    return pathname === "/";
  }
  return pathname === tabPath || pathname.startsWith(`${tabPath}/`);
}

export function buildAgentPath(
  agent: string,
  searchParams?: URLSearchParams,
): string {
  const basePath = `/agents/${encodeURIComponent(agent)}`;
  if (!searchParams) {
    return basePath;
  }
  const carried = new URLSearchParams();
  for (const key of ["repo", "window", "from", "to"]) {
    const value = searchParams.get(key);
    if (value !== null && value.length > 0) {
      carried.set(key, value);
    }
  }
  const query = carried.toString();
  return query.length > 0 ? `${basePath}?${query}` : basePath;
}

export function buildIssuePath(
  issueNumber: number,
  repo?: string | null,
): string {
  if (!isPositiveInteger(issueNumber)) {
    return "/issues";
  }
  const basePath = `/issues/${issueNumber}`;
  if (repo && isValidRepoSlug(repo)) {
    const params = new URLSearchParams();
    params.set("repo", repo);
    return `${basePath}?${params.toString()}`;
  }
  return basePath;
}

export type IssuesStatusLinkFilter =
  "in_progress,awaiting_review" | "awaiting_human_merge" | "escalated";

export function buildIssuesStatusPath(
  status: IssuesStatusLinkFilter,
  repo?: string | null,
): string {
  const base = `/issues?status=${status}`;
  if (repo && isValidRepoSlug(repo)) {
    return `${base}&repo=${encodeURIComponent(repo)}`;
  }
  return base;
}

function tabParams(
  targetPath: string,
  currentSearchParams: URLSearchParams,
): URLSearchParams {
  const carried = new URLSearchParams();
  const keysToCarry = routeSupportsAgentFilter(targetPath)
    ? ["repo", "agent", "window", "from", "to"]
    : ["repo", "window", "from", "to"];

  for (const key of keysToCarry) {
    const value = currentSearchParams.get(key);
    if (value !== null && value.length > 0) {
      carried.set(key, value);
    }
  }

  return carried;
}

export function buildOutstandingIssuesPath(
  repo: string,
  agent: string,
  searchParams: URLSearchParams,
): string {
  const params = tabParams("/issues", searchParams);
  params.set("repo", repo);
  params.set("agent", agent);
  params.set("escalation", "outstanding");
  return `/issues?${params.toString()}`;
}

export function buildTabHref(
  targetPath: string,
  currentSearchParams: URLSearchParams,
): string {
  const query = tabParams(targetPath, currentSearchParams).toString();
  return query.length > 0 ? `${targetPath}?${query}` : targetPath;
}
