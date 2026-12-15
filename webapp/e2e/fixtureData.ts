export const REPO_ALPHA = "octo/alpha";
export const REPO_BETA = "octo/beta";

export const AGENT_ALEJANDRO = "octo-agent-alejandro[bot]";
export const AGENT_ALEJANDRO_ENCODED = encodeURIComponent(AGENT_ALEJANDRO);

export const AGENT_BEATRIZ = "octo-agent-beatriz[bot]";
export const AGENT_BEATRIZ_ENCODED = encodeURIComponent(AGENT_BEATRIZ);

export const AGENT_CARLOS = "octo-agent-carlos[bot]";

export const ISSUE_ALPHA_MERGED = 101;
export const PR_ALPHA_MERGED = 201;

export const ISSUE_ALPHA_ACTIVE = 102;
export const PR_ALPHA_ACTIVE = 202;

export const ISSUE_ALPHA_ESCALATED = 103;
export const PR_ALPHA_ESCALATED = 203;

export const ISSUE_BETA_MERGED = 301;
export const PR_BETA_MERGED = 401;

export const ISSUE_BETA_HANDOFF = 302;
export const PR_BETA_HANDOFF = 402;

export const CONWIP_CAP_ALPHA = 4;
export const CONWIP_CAP_BETA = 3;

export const COMMAND_FINGERPRINT = "./tools/check";
export const CI_CHECK_NAME = "rust-test";

export interface RouteDescriptor {
  readonly name: string;
  readonly path: string;
  readonly expectedHeading: string;
}

export const ALL_ACTIVE_ROUTES: ReadonlyArray<RouteDescriptor> = [
  {
    name: "Live Agent Fleet",
    path: "/",
    expectedHeading: "Live Agent Fleet",
  },
  {
    name: "Agents Roster",
    path: "/agents",
    expectedHeading: "Agents",
  },
  {
    name: "Agent Detail ([bot])",
    path: `/agents/${AGENT_ALEJANDRO_ENCODED}`,
    expectedHeading: AGENT_ALEJANDRO,
  },
  {
    name: "Factory Metrics",
    path: "/kpis",
    expectedHeading: "Factory Metrics",
  },
  {
    name: "Issues Index",
    path: "/issues",
    expectedHeading: "Issues",
  },
  {
    name: "Issue Trace Drill-Down",
    path: `/issues/${ISSUE_ALPHA_MERGED}?repo=${encodeURIComponent(REPO_ALPHA)}`,
    expectedHeading: `Issue #${ISSUE_ALPHA_MERGED}`,
  },
];
