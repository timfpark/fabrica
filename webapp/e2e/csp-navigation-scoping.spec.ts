import { expect, test } from "@playwright/test";
import {
  AGENT_ALEJANDRO,
  AGENT_ALEJANDRO_ENCODED,
  AGENT_BEATRIZ,
  AGENT_BEATRIZ_ENCODED,
  AGENT_CARLOS,
  ALL_ACTIVE_ROUTES,
  CI_CHECK_NAME,
  ISSUE_ALPHA_ACTIVE,
  ISSUE_ALPHA_MERGED,
  ISSUE_BETA_HANDOFF,
  ISSUE_BETA_MERGED,
  REPO_ALPHA,
  REPO_BETA,
} from "./fixtureData.ts";
import {
  assertStrictUiCspHeader,
  assertZeroInlineStyleAttributes,
  attachBrowserGuards,
} from "./harness.ts";

test.describe("Observability Web UI CSP, routing, and SVG charts", () => {
  test("renders all active routes under strict CSP with zero violations or console errors", async ({
    page,
  }) => {
    const guards = await attachBrowserGuards(page);

    for (const route of ALL_ACTIVE_ROUTES) {
      const response = await page.goto(route.path, {
        waitUntil: "domcontentloaded",
      });
      assertStrictUiCspHeader(response, `${route.name} (${route.path})`);

      await expect(
        page.getByRole("heading", { level: 1, name: route.expectedHeading }),
      ).toBeVisible();

      // Ensure async data fetch settles out of loading state.
      await expect(page.getByText(/^Loading /)).toHaveCount(0);

      await assertZeroInlineStyleAttributes(page, route.name);
      await guards.assertClean(route.name);
    }
  });

  test("displays Factory Metrics without a Backlog tab and redirects /backlog to /kpis preserving global query parameters", async ({
    page,
  }) => {
    const guards = await attachBrowserGuards(page);

    const legacyPath = `/backlog?repo=${encodeURIComponent(REPO_BETA)}&agent=${AGENT_BEATRIZ_ENCODED}&window=7d`;
    const response = await page.goto(legacyPath, {
      waitUntil: "domcontentloaded",
    });
    assertStrictUiCspHeader(response, legacyPath);

    await expect(page).toHaveURL(
      new RegExp(
        `/kpis\\?repo=${encodeURIComponent(REPO_BETA)}&agent=${AGENT_BEATRIZ_ENCODED}&window=7d$`,
      ),
    );
    await expect(
      page.getByRole("heading", { level: 1, name: "Factory Metrics" }),
    ).toBeVisible();
    await expect(page.getByText(/^Loading /)).toHaveCount(0);

    const primaryNav = page.getByRole("navigation", { name: "Primary" });
    await expect(
      primaryNav.getByRole("link", { name: "Factory Metrics" }),
    ).toHaveAttribute("aria-current", "page");
    await expect(primaryNav.getByRole("link", { name: "Backlog" })).toHaveCount(
      0,
    );
    await expect(primaryNav.getByRole("link", { name: "KPIs" })).toHaveCount(0);

    await expect(page.getByLabel("Repository", { exact: true })).toHaveValue(
      REPO_BETA,
    );
    await expect(page.getByLabel("Agent", { exact: true })).toHaveValue(
      AGENT_BEATRIZ,
    );
    await expect(page.getByRole("button", { name: "7d" })).toHaveAttribute(
      "aria-pressed",
      "true",
    );

    await assertZeroInlineStyleAttributes(page, "/backlog redirect");
    await guards.assertClean("/backlog redirect");
  });

  test("renders and interactively inspects all three declarative SVG charts under style-src 'self'", async ({
    page,
  }) => {
    const guards = await attachBrowserGuards(page);

    // 1 & 2. /kpis: ThroughputBarChart, 8-bucket PhaseWaitStackedBar + CI TrendSparkline charts
    const kpisResponse = await page.goto("/kpis", {
      waitUntil: "domcontentloaded",
    });
    assertStrictUiCspHeader(kpisResponse, "/kpis");
    await expect(
      page.getByRole("heading", {
        level: 1,
        name: "Factory Metrics",
      }),
    ).toBeVisible();

    // Chart 0: ThroughputBarChart (strict-CSP geometric SVG stacked bars)
    const throughputSvg = page.locator(
      'svg[role="group"][aria-label*="Merged PR throughput stacked bar chart"]',
    );
    await expect(throughputSvg).toBeVisible();
    await expect(throughputSvg.locator("text")).toHaveCount(0);

    // Chart 1: 8-bucket Option A stacked phase-wait bar
    const phaseWaitSvg = page.locator(
      'svg[role="img"][aria-label*="8-bucket additive mean phase-wait breakdown"]',
    );
    await expect(phaseWaitSvg).toBeVisible();
    expect(await phaseWaitSvg.locator("rect").count()).toBeGreaterThanOrEqual(
      8,
    );

    const legendButtons = page.locator(
      'ul[aria-label="Phase-wait legend"] button',
    );
    await expect(legendButtons).toHaveCount(8);
    await legendButtons.first().click();
    await expect(page.getByTestId("phase-wait-inspector")).toContainText(
      "Mean",
    );

    // Chart 2: Rolling CI baseline TrendSparkline charts (PR + main)
    await expect(page.getByText(CI_CHECK_NAME).first()).toBeVisible();

    const sparklineSvgs = page.locator(
      'svg[role="img"][aria-label*="samples chronologically"]',
    );
    await expect(sparklineSvgs.first()).toBeVisible();
    expect(await sparklineSvgs.count()).toBeGreaterThanOrEqual(2);
    await expect(sparklineSvgs.first().locator("path")).toHaveCount(1);
    expect(
      await sparklineSvgs.first().locator("circle").count(),
    ).toBeGreaterThanOrEqual(2);

    const inspectSparklineBtn = page
      .getByRole("button", { name: /^Inspect .* samples/ })
      .first();
    await inspectSparklineBtn.focus();
    await page.keyboard.press("ArrowLeft");
    await expect(inspectSparklineBtn).toContainText("/");

    await assertZeroInlineStyleAttributes(page, "/kpis charts");
    await guards.assertClean("/kpis charts");

    // Chart 3: /issues/101?repo=octo%2Falpha: horizontal PhaseGanttTimeline
    const issuePath = `/issues/${ISSUE_ALPHA_MERGED}?repo=${encodeURIComponent(REPO_ALPHA)}`;
    const issueResponse = await page.goto(issuePath, {
      waitUntil: "domcontentloaded",
    });
    assertStrictUiCspHeader(issueResponse, issuePath);
    await expect(
      page.getByRole("heading", {
        level: 1,
        name: `Issue #${ISSUE_ALPHA_MERGED}`,
      }),
    ).toBeVisible();

    const ganttContainer = page.getByTestId("phase-gantt-timeline");
    await expect(ganttContainer).toBeVisible();

    const ganttSvg = ganttContainer.locator(
      'svg[role="img"][aria-label*="Horizontal wall-clock phase-span timeline"]',
    );
    await expect(ganttSvg).toBeVisible();
    expect(
      await ganttSvg.locator('[data-testid^="gantt-bar-"]').count(),
    ).toBeGreaterThanOrEqual(3);
    expect(
      await ganttSvg
        .locator('[data-testid^="gantt-human-pause-band-"]')
        .count(),
    ).toBeGreaterThanOrEqual(1);
    expect(
      await ganttSvg.locator('[data-testid^="gantt-handoff-marker-"]').count(),
    ).toBeGreaterThanOrEqual(1);

    // Click a phase span bar and verify docked HTML inspector updates.
    await ganttSvg.locator('[data-testid="gantt-bar-0"]').click();
    await expect(page.getByTestId("phase-gantt-inspector")).toContainText(
      "Span #1",
    );

    await assertZeroInlineStyleAttributes(page, "/issues/101 Gantt chart");
    await guards.assertClean("/issues/101 Gantt chart");
  });

  test("retains captured securitypolicyviolation events across full-page navigations", async ({
    page,
  }) => {
    const guards = await attachBrowserGuards(page);

    await page.goto("/", { waitUntil: "domcontentloaded" });
    await expect(
      page.getByRole("heading", { level: 1, name: "Live Agent Fleet" }),
    ).toBeVisible();

    // Intentionally violate style-src 'self' to verify real browser CSP capture.
    await page.evaluate(() => {
      const probe = document.createElement("div");
      document.body.appendChild(probe);
      probe.setAttribute("style", "color: red");
    });

    await expect
      .poll(async () => (await guards.getCspViolations()).length)
      .toBeGreaterThanOrEqual(1);

    // Navigate to a new document (re-running addInitScript) and confirm
    // violations captured on the previous document remain preserved.
    await page.goto("/agents", { waitUntil: "domcontentloaded" });
    await expect(
      page.getByRole("heading", { level: 1, name: "Agents" }),
    ).toBeVisible();

    const violations = await guards.getCspViolations();
    expect(violations.length).toBeGreaterThanOrEqual(1);
    expect(
      violations.some((v) => v.effectiveDirective.startsWith("style-src")),
    ).toBe(true);
  });
});

test.describe("RFC 3986 percent-encoded [bot] deep-link navigation", () => {
  test("preserves %5Bbot%5D across client-side navigation from Fleet and Agents views", async ({
    page,
  }) => {
    const guards = await attachBrowserGuards(page);

    // Client-side navigation from Fleet card (/)
    await page.goto("/", { waitUntil: "domcontentloaded" });
    const alejandroAlphaCard = page.getByRole("article", {
      name: `${AGENT_ALEJANDRO} on ${REPO_ALPHA}`,
    });
    await expect(alejandroAlphaCard).toBeVisible();

    await alejandroAlphaCard
      .getByRole("link", { name: AGENT_ALEJANDRO })
      .click();

    await expect(page).toHaveURL(
      new RegExp(`/agents/${AGENT_ALEJANDRO_ENCODED}(?:\\?.*)?$`),
    );
    await expect(
      page.getByRole("heading", { level: 1, name: AGENT_ALEJANDRO }),
    ).toBeVisible();
    const main = page.getByRole("main");
    await expect(main.getByText(REPO_ALPHA).first()).toBeVisible();
    await expect(main.getByText(REPO_BETA).first()).toBeVisible();

    // Client-side navigation via Agents roster (/agents)
    await page
      .getByRole("navigation", { name: "Primary" })
      .getByRole("link", { name: "Agents" })
      .click();
    await expect(
      page.getByRole("heading", { level: 1, name: "Agents" }),
    ).toBeVisible();

    await page.getByRole("link", { name: AGENT_BEATRIZ }).first().click();
    await expect(page).toHaveURL(
      new RegExp(`/agents/${AGENT_BEATRIZ_ENCODED}(?:\\?.*)?$`),
    );
    await expect(
      page.getByRole("heading", { level: 1, name: AGENT_BEATRIZ }),
    ).toBeVisible();

    await guards.assertClean("client-side [bot] navigation");
  });

  test("serves SPA fallback cleanly on direct full-page load and reload of %5Bbot%5D URLs", async ({
    page,
  }) => {
    const guards = await attachBrowserGuards(page);

    const directPath = `/agents/${AGENT_ALEJANDRO_ENCODED}`;
    const response = await page.goto(directPath, {
      waitUntil: "domcontentloaded",
    });
    assertStrictUiCspHeader(response, directPath);
    expect(page.url()).toContain(AGENT_ALEJANDRO_ENCODED);

    await expect(
      page.getByRole("heading", { level: 1, name: AGENT_ALEJANDRO }),
    ).toBeVisible();
    await expect(page.getByTestId("agent-event-count")).toBeVisible();
    await guards.assertClean(`direct load ${directPath}`);

    // Reload preserves percent-encoded URL and renders activity without error.
    const reloadResponse = await page.reload({ waitUntil: "domcontentloaded" });
    assertStrictUiCspHeader(reloadResponse, `reload ${directPath}`);
    expect(page.url()).toContain(AGENT_ALEJANDRO_ENCODED);
    await expect(
      page.getByRole("heading", { level: 1, name: AGENT_ALEJANDRO }),
    ).toBeVisible();
    await guards.assertClean(`reload ${directPath}`);

    // Direct load with both %5Bbot%5D and ?repo= query parameter.
    const scopedBotPath = `/agents/${AGENT_BEATRIZ_ENCODED}?repo=${encodeURIComponent(REPO_BETA)}`;
    const scopedResponse = await page.goto(scopedBotPath, {
      waitUntil: "domcontentloaded",
    });
    assertStrictUiCspHeader(scopedResponse, scopedBotPath);
    expect(page.url()).toContain(AGENT_BEATRIZ_ENCODED);
    await expect(
      page.getByRole("heading", { level: 1, name: AGENT_BEATRIZ }),
    ).toBeVisible();
    await expect(page.getByLabel("Repository", { exact: true })).toHaveValue(
      REPO_BETA,
    );

    await guards.assertClean(`direct load ${scopedBotPath}`);
  });
});

test.describe("All repositories vs. ?repo= scoping transitions", () => {
  test("scopes Fleet, Issues, Factory Metrics, and Agents when switching repositories", async ({
    page,
  }) => {
    const guards = await attachBrowserGuards(page);

    // 1. Start in All repositories mode on /
    await page.goto("/", { waitUntil: "domcontentloaded" });
    const repoSelect = page.getByLabel("Repository", { exact: true });
    await expect(repoSelect).toHaveValue("");

    await expect(
      page.getByRole("article", {
        name: `${AGENT_ALEJANDRO} on ${REPO_ALPHA}`,
      }),
    ).toBeVisible();
    await expect(
      page.getByRole("article", {
        name: `${AGENT_BEATRIZ} on ${REPO_BETA}`,
      }),
    ).toBeVisible();
    await expect(
      page.getByRole("article", {
        name: `${AGENT_CARLOS} on ${REPO_ALPHA}`,
      }),
    ).toBeVisible();

    // 2. Scope to octo/alpha
    await repoSelect.selectOption(REPO_ALPHA);
    await expect(page).toHaveURL(/[?&]repo=octo(%2F|\/)alpha/);

    await expect(
      page.getByRole("article", {
        name: `${AGENT_ALEJANDRO} on ${REPO_ALPHA}`,
      }),
    ).toBeVisible();
    await expect(
      page.getByRole("article", {
        name: `${AGENT_BEATRIZ} on ${REPO_BETA}`,
      }),
    ).toHaveCount(0);

    // 3. Navigate to /issues and verify ?repo=octo/alpha carries over & defaults to Merged
    const primaryNav = page.getByRole("navigation", { name: "Primary" });
    await primaryNav.getByRole("link", { name: "Issues" }).click();
    await expect(page).toHaveURL(/\/issues\?.*repo=octo(%2F|\/)alpha/);
    const statusSelect = page.getByLabel("Lifecycle status");
    await expect(statusSelect).toHaveValue("merged");
    await expect(
      page.getByRole("link", { name: `#${ISSUE_ALPHA_MERGED}` }),
    ).toBeVisible();
    await expect(
      page.getByRole("link", { name: `#${ISSUE_ALPHA_ACTIVE}` }),
    ).toHaveCount(0);
    await expect(
      page.getByRole("link", { name: `#${ISSUE_BETA_MERGED}` }),
    ).toHaveCount(0);

    // Switch to All statuses (?status=all) to inspect active rows alongside merged ones
    await statusSelect.selectOption("all");
    await expect(page).toHaveURL(/[?&]status=all/);
    await expect(
      page.getByRole("link", { name: `#${ISSUE_ALPHA_ACTIVE}` }),
    ).toBeVisible();

    // 4. Switch to octo/beta on /issues
    await repoSelect.selectOption(REPO_BETA);
    await expect(page).toHaveURL(/\/issues\?.*repo=octo(%2F|\/)beta/);
    await expect(
      page.getByRole("link", { name: `#${ISSUE_BETA_MERGED}` }),
    ).toBeVisible();
    await expect(
      page.getByRole("link", { name: `#${ISSUE_BETA_HANDOFF}` }),
    ).toBeVisible();
    await expect(
      page.getByRole("link", { name: `#${ISSUE_ALPHA_MERGED}` }),
    ).toHaveCount(0);

    // 5. Carry ?repo=octo/beta to /kpis (Factory Metrics) and confirm Backlog tab is retired
    await expect(primaryNav.getByRole("link", { name: "Backlog" })).toHaveCount(
      0,
    );
    await primaryNav.getByRole("link", { name: "Factory Metrics" }).click();
    await expect(page).toHaveURL(/\/kpis\?.*repo=octo(%2F|\/)beta/);
    await expect(
      page.getByRole("heading", { level: 1, name: "Factory Metrics" }),
    ).toBeVisible();
    await expect(page.getByTestId("kpi-merged-prs")).toContainText("1");

    // 6. Reset to All repositories and confirm cross-repo aggregate returns
    await repoSelect.selectOption("");
    await expect(page).not.toHaveURL(/[?&]repo=/);
    await expect(page.getByTestId("kpi-merged-prs")).toContainText("2");

    await guards.assertClean("repository scoping transitions");
  });
});

test.describe("Light and dark prefers-color-scheme rendering", () => {
  test("renders all routes and SVG charts cleanly across light and dark color schemes", async ({
    page,
  }) => {
    const guards = await attachBrowserGuards(page);
    const backgroundByScheme: Record<"light" | "dark", string> = {
      light: "",
      dark: "",
    };

    for (const colorScheme of ["light", "dark"] as const) {
      await page.emulateMedia({ colorScheme });

      for (const route of ALL_ACTIVE_ROUTES) {
        const response = await page.goto(route.path, {
          waitUntil: "domcontentloaded",
        });
        assertStrictUiCspHeader(response, `${colorScheme} ${route.name}`);
        await expect(
          page.getByRole("heading", { level: 1, name: route.expectedHeading }),
        ).toBeVisible();
        await expect(page.getByText(/^Loading /)).toHaveCount(0);

        if (route.path === "/") {
          const themeProbe = await page.evaluate(() => ({
            prefersDark: window.matchMedia("(prefers-color-scheme: dark)")
              .matches,
            bg: window.getComputedStyle(document.body).backgroundColor,
          }));
          expect(themeProbe.prefersDark).toBe(colorScheme === "dark");
          backgroundByScheme[colorScheme] = themeProbe.bg;
        }

        if (route.path === "/kpis") {
          await expect(
            page.locator(
              'svg[role="img"][aria-label*="8-bucket additive mean phase-wait breakdown"]',
            ),
          ).toBeVisible();
          const themeSparklines = page.locator(
            'svg[role="img"][aria-label*="samples chronologically"]',
          );
          await expect(themeSparklines.first()).toBeVisible();
          expect(await themeSparklines.count()).toBeGreaterThanOrEqual(2);
        }

        if (route.path.startsWith("/issues/")) {
          await expect(page.getByTestId("phase-gantt-timeline")).toBeVisible();
        }

        await assertZeroInlineStyleAttributes(
          page,
          `${colorScheme} ${route.name}`,
        );
        await guards.assertClean(`${colorScheme} ${route.name}`);
      }
    }

    expect(
      backgroundByScheme.light,
      "Expected distinct computed light and dark background colors",
    ).not.toBe(backgroundByScheme.dark);
  });
});
