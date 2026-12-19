import { AxeBuilder } from "@axe-core/playwright";
import { expect, test } from "@playwright/test";
import type { Page } from "@playwright/test";
import { ALL_ACTIVE_ROUTES, REPO_BETA } from "./fixtureData.ts";
import type { RouteDescriptor } from "./fixtureData.ts";
import {
  assertStrictUiCspHeader,
  assertZeroInlineStyleAttributes,
  assertZeroSvgTextElements,
  attachBrowserGuards,
} from "./harness.ts";

const WCAG_21_AA_TAGS = ["wcag2a", "wcag2aa", "wcag21a", "wcag21aa"] as const;

const COLOR_SCHEMES = ["light", "dark"] as const;

interface AuditRouteDescriptor extends RouteDescriptor {
  readonly expectedUrlPattern?: RegExp;
  readonly isKpisView?: boolean;
  readonly isIssueDetailView?: boolean;
}

const BACKLOG_REDIRECT_ROUTE: AuditRouteDescriptor = {
  name: "Legacy /backlog redirect -> /kpis",
  path: `/backlog?repo=${encodeURIComponent(REPO_BETA)}&window=7d`,
  expectedHeading: "Factory Metrics",
  expectedUrlPattern: new RegExp(
    `/kpis\\?repo=${encodeURIComponent(REPO_BETA)}&window=7d$`,
  ),
  isKpisView: true,
};

const AUDIT_ROUTES: ReadonlyArray<AuditRouteDescriptor> = [
  ...ALL_ACTIVE_ROUTES.map((route) => ({
    ...route,
    ...(route.path === "/kpis" ? { isKpisView: true } : {}),
    ...(route.path.startsWith("/issues/") ? { isIssueDetailView: true } : {}),
  })),
  BACKLOG_REDIRECT_ROUTE,
];

type AxeViolation = Awaited<
  ReturnType<AxeBuilder["analyze"]>
>["violations"][number];

function formatBlockingViolations(
  contextLabel: string,
  violations: ReadonlyArray<AxeViolation>,
): string {
  if (violations.length === 0) {
    return `No critical or serious WCAG 2.1 AA violations on ${contextLabel}`;
  }

  const details = violations.map((violation) => {
    const nodes = violation.nodes
      .map((node) => {
        const target = node.target.join(" ");
        const summary = node.failureSummary ?? "";
        return `    - target: ${target}\n      html: ${node.html}\n      ${summary}`;
      })
      .join("\n");
    return `  * [${violation.impact ?? "unknown"}] ${violation.id}: ${violation.help} (${violation.helpUrl})\n${nodes}`;
  });

  return `Found ${violations.length} critical/serious WCAG 2.1 AA violation(s) on ${contextLabel}:\n${details.join("\n")}`;
}

async function waitForRouteSettled(
  page: Page,
  route: AuditRouteDescriptor,
): Promise<void> {
  if (route.expectedUrlPattern !== undefined) {
    await expect(page).toHaveURL(route.expectedUrlPattern);
  }

  await expect(
    page.getByRole("heading", { level: 1, name: route.expectedHeading }),
  ).toBeVisible();
  await expect(page.getByText(/^Loading /)).toHaveCount(0);

  if (route.path === "/") {
    await page
      .getByRole("button", { name: /Show \d+ outstanding handoff/ })
      .first()
      .click();
    await expect(
      page.getByRole("list", { name: "Outstanding handoffs" }),
    ).toBeVisible();
  }

  if (route.isKpisView === true) {
    await expect(page.getByTestId("conwip-capacity-bar")).toBeVisible();
    await expect(page.getByTestId("throughput-bar-chart")).toBeVisible();
    await expect(page.getByTestId("productivity-inspector")).toBeVisible();
    await expect(page.getByTestId("phase-wait-inspector")).toBeVisible();
    await expect(
      page
        .locator('svg[role="img"][aria-label*="samples chronologically"]')
        .first(),
    ).toBeVisible();
  }

  if (route.isIssueDetailView === true) {
    await expect(page.getByTestId("phase-gantt-timeline")).toBeVisible();
  }
}

for (const colorScheme of COLOR_SCHEMES) {
  test.describe(`WCAG 2.1 AA accessibility audit (${colorScheme} mode)`, () => {
    for (const route of AUDIT_ROUTES) {
      test(`${route.name} (${route.path}) has zero critical or serious WCAG 2.1 AA violations`, async ({
        page,
      }) => {
        const contextLabel = `${colorScheme} mode ${route.name} (${route.path})`;

        await page.emulateMedia({ colorScheme });
        const guards = await attachBrowserGuards(page);

        const response = await page.goto(route.path, {
          waitUntil: "domcontentloaded",
        });
        assertStrictUiCspHeader(response, contextLabel);

        await waitForRouteSettled(page, route);

        const prefersDark = await page.evaluate(
          () => window.matchMedia("(prefers-color-scheme: dark)").matches,
        );
        expect(prefersDark).toBe(colorScheme === "dark");

        const results = await new AxeBuilder({ page })
          .withTags([...WCAG_21_AA_TAGS])
          .analyze();

        const blockingViolations = results.violations.filter(
          (violation) =>
            violation.impact === "critical" || violation.impact === "serious",
        );

        expect(
          blockingViolations,
          formatBlockingViolations(contextLabel, blockingViolations),
        ).toEqual([]);

        await assertZeroInlineStyleAttributes(page, contextLabel);
        await assertZeroSvgTextElements(page, contextLabel);
        await guards.assertClean(contextLabel);
      });
    }
  });
}
