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
  readonly prepare?: (page: Page) => Promise<void>;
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
  ...ALL_ACTIVE_ROUTES.flatMap<AuditRouteDescriptor>((route) => {
    if (route.path === "/kpis") {
      const metrics = { ...route, isKpisView: true };
      return [
        metrics,
        {
          ...metrics,
          name: "Factory Metrics with pinned Rework and focused sparkline",
          prepare: pinReworkAndFocusSparkline,
        },
        {
          ...metrics,
          name: "Factory Metrics with invalid custom time window",
          prepare: submitInvalidTimeWindow,
        },
      ];
    }
    if (route.path.startsWith("/issues/")) {
      const detail = { ...route, isIssueDetailView: true };
      return [
        detail,
        {
          ...detail,
          name: "Issue Trace with pinned timeline gap",
          prepare: pinTimelineSpan,
        },
      ];
    }
    return [route];
  }),
  BACKLOG_REDIRECT_ROUTE,
];

async function pinReworkAndFocusSparkline(page: Page): Promise<void> {
  const rework = page
    .getByRole("list", { name: "Phase-wait legend" })
    .getByRole("button", { name: /^Rework/ });
  await rework.click();
  await expect(rework).toHaveAttribute("aria-pressed", "true");

  const sparkline = page
    .getByRole("button", { name: /^Inspect .* samples/ })
    .first();
  await sparkline.focus();
  await expect(sparkline).toBeFocused();
  await expect(sparkline).toHaveText(/^‹ \d+\/\d+ ›$/);
  await expect(
    page.getByTestId("phase-wait-rework-subattribution"),
  ).toBeVisible();
}

async function submitInvalidTimeWindow(page: Page): Promise<void> {
  await page.getByRole("button", { name: "Custom", exact: true }).click();
  const form = page.getByRole("form", { name: "Custom RFC 3339 time window" });
  await form.getByRole("textbox", { name: "From" }).fill("not-a-timestamp");
  await form.getByRole("button", { name: "Apply" }).click();
  const alert = form.getByRole("alert");
  await expect(alert).toBeVisible();
  await expect(alert).toContainText("Enter valid RFC 3339 timestamps");
}

async function pinTimelineSpan(page: Page): Promise<void> {
  const timeline = page.getByTestId("phase-gantt-timeline");
  const span = timeline
    .getByRole("button", { name: /^Inspect span #\d+: Unattributed gap/ })
    .first();
  await span.click();
  await expect(span).toHaveAttribute("aria-pressed", "true");
  const inspector = timeline.getByTestId("phase-gantt-inspector");
  await expect(
    inspector.getByTestId("phase-gantt-gap-diagnostics"),
  ).toBeVisible();
  await expect(
    inspector.getByRole("button", { name: "Clear selection" }),
  ).toBeVisible();
}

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

        await route.prepare?.(page);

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
