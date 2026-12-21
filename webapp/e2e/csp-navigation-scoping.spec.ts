import { expect, test } from "@playwright/test";
import {
  AGENT_ALEJANDRO,
  AGENT_ALEJANDRO_ENCODED,
  AGENT_BEATRIZ,
  AGENT_BEATRIZ_ENCODED,
  AGENT_CARLOS,
  ALL_ACTIVE_ROUTES,
  CI_CHECK_NAME,
  COMMAND_FINGERPRINT,
  CONWIP_CAP_ALPHA,
  CONWIP_CAP_BETA,
  ISSUE_ALPHA_ACTIVE,
  ISSUE_ALPHA_ESCALATED,
  ISSUE_ALPHA_MERGED,
  ISSUE_BETA_HANDOFF,
  ISSUE_BETA_MERGED,
  PR_ALPHA_ESCALATED,
  PR_BETA_MERGED,
  REPO_ALPHA,
  REPO_BETA,
} from "./fixtureData.ts";
import {
  assertStrictUiCspHeader,
  assertZeroInlineStyleAttributes,
  assertZeroSvgTextElements,
  attachBrowserGuards,
} from "./harness.ts";

test.describe("Observability Web UI CSP, routing, and SVG charts", () => {
  test("the favicon and navigation logo share a loadable SVG on deep links", async ({
    page,
  }) => {
    await page.goto(`/agents/${AGENT_ALEJANDRO_ENCODED}`);
    const icon = await page
      .locator('link[rel="icon"]')
      .evaluate((link: HTMLLinkElement) => link.href);
    const brand = page.getByRole("link", { name: "Fabrica", exact: true });
    const mask = await brand.evaluate(
      (link) => getComputedStyle(link, "::before").maskImage,
    );
    expect(mask).toContain(icon);
    const response = await page.request.get(icon);
    expect(response.ok()).toBe(true);
    expect(response.headers()["content-type"]).toContain("image/svg+xml");
  });

  test("Fleet handoff wraps on narrow screens and supports keyboard navigation after reload", async ({
    page,
  }) => {
    const guards = await attachBrowserGuards(page);
    await page.setViewportSize({ width: 360, height: 800 });
    await page.goto("/");
    const card = page.getByRole("article", {
      name: `${AGENT_CARLOS} on ${REPO_ALPHA}`,
    });
    const handoff = card.getByRole("note", { name: "Escalation" });
    await expect(handoff).toContainText("Needs attention");
    await page.reload();
    await expect(card).toContainText("transient git fetch timeout");
    await expect(handoff).toContainText("CI repair attempts exhausted");
    await expect(handoff).toContainText("Assigned to @octo-maintainer");
    const toggle = card.getByRole("button", { name: /outstanding handoff/ });
    await toggle.focus();
    await page.keyboard.press("Enter");
    await expect(toggle).toHaveAttribute("aria-expanded", "true");
    const list = card.getByRole("list", { name: "Outstanding handoffs" });
    await expect(list.getByRole("listitem")).toHaveCount(1);
    await page.keyboard.press("Tab");
    await expect(
      card.getByRole("link", { name: /View outstanding issues only/ }),
    ).toBeFocused();
    await page.keyboard.press("Shift+Tab");
    await page.keyboard.press("Space");
    await expect(toggle).toHaveAttribute("aria-expanded", "false");
    await expect(list).toHaveCount(0);
    expect(
      await handoff.evaluate(
        (el) =>
          el.scrollWidth <= el.clientWidth &&
          el.getBoundingClientRect().right <= window.innerWidth,
      ),
    ).toBe(true);
    const diagnostic = handoff.getByRole("link", {
      name: "View escalation on GitHub",
    });
    await expect(diagnostic).toHaveAttribute(
      "href",
      `https://github.com/${REPO_ALPHA}/pull/${PR_ALPHA_ESCALATED}#issuecomment-9876`,
    );
    await handoff
      .getByRole("link", { name: `PR #${PR_ALPHA_ESCALATED} on GitHub` })
      .focus();
    await page.keyboard.press("Tab");
    await expect(diagnostic).toBeFocused();
    await page.keyboard.press("Tab");
    await expect(
      handoff.getByRole("link", { name: "Issue timeline" }),
    ).toBeFocused();
    await page.keyboard.press("Enter");
    await expect(
      page.getByRole("heading", {
        level: 1,
        name: `Issue #${ISSUE_ALPHA_ESCALATED}`,
      }),
    ).toBeVisible();
    await guards.assertClean("Fleet handoff");
  });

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
      await assertZeroSvgTextElements(page, route.name);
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
    await expect(page.getByTestId("band1-agent-scope-note")).toContainText(
      AGENT_BEATRIZ,
    );

    await assertZeroInlineStyleAttributes(page, "/backlog redirect");
    await assertZeroSvgTextElements(page, "/backlog redirect");
    await guards.assertClean("/backlog redirect");
  });

  test("inspects seeded productivity and scoped contributors under strict CSP", async ({
    page,
  }) => {
    const guards = await attachBrowserGuards(page);
    const response = await page.goto(
      `/kpis?repo=${encodeURIComponent(REPO_BETA)}&agent=${AGENT_BEATRIZ_ENCODED}&window=90d&bucket=month&rolling=7d`,
    );
    assertStrictUiCspHeader(response, "/kpis");
    await expect(page.getByTestId("productivity-summary")).toContainText(
      "5.00 autonomous PRs / active agent-hour",
    );
    const slider = page.getByRole("slider", { name: /Inspect autonomous PRs/ });
    await slider.press("Home");
    await expect(slider).toHaveValue("1");
    await slider.press("ArrowRight");
    await expect(slider).toHaveValue("2");
    await slider.press("End");
    await expect(page.getByTestId("productivity-inspector")).toContainText(
      "1 autonomous merge / 0.20 measured hours",
    );
    await page
      .getByRole("button", { name: "Period contributors" })
      .press("Enter");
    await expect(
      page.getByRole("link", { name: `PR #${PR_BETA_MERGED}` }),
    ).toHaveAttribute(
      "href",
      `https://github.com/${REPO_BETA}/pull/${PR_BETA_MERGED}`,
    );
    await expect(
      page.getByRole("link", { name: `Issue #${ISSUE_BETA_MERGED}` }),
    ).toHaveAttribute(
      "href",
      `/issues/${ISSUE_BETA_MERGED}?repo=${encodeURIComponent(REPO_BETA)}&agent=${AGENT_BEATRIZ_ENCODED}&window=90d&bucket=month&rolling=7d`,
    );
    await page.getByText("Productivity data table").click();
    await expect(
      page.getByRole("table", { name: "Autonomous delivery by period" }),
    ).toBeVisible();
    await assertZeroInlineStyleAttributes(page, "/kpis productivity");
    await assertZeroSvgTextElements(page, "/kpis productivity");
    await guards.assertClean("/kpis productivity");
  });

  test("renders and interactively inspects all Factory Metrics bands and declarative SVG charts under style-src 'self'", async ({
    page,
  }) => {
    const guards = await attachBrowserGuards(page);
    const totalCap = CONWIP_CAP_ALPHA + CONWIP_CAP_BETA;

    // 1. /kpis: Band 1 CONWIP gauge, Band 2 ThroughputBarChart & 8-bucket PhaseWaitStackedBar, Band 3 CI TrendSparkline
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
    await expect(page.getByText(/^Loading /)).toHaveCount(0);

    // Band 1: Live Floor Capacity CONWIP gauge
    const band1 = page.getByTestId("kpis-band-1");
    await expect(band1).toBeVisible();
    await expect(page.getByTestId("band1-live-badge")).toContainText(
      "Live · right now",
    );

    const conwipBar = page.getByTestId("conwip-capacity-bar");
    await expect(conwipBar).toBeVisible();
    await expect(conwipBar.getByTestId("conwip-cap-unreported")).toHaveCount(0);

    const aggregateRow = conwipBar.getByTestId("conwip-aggregate");
    await expect(aggregateRow).toBeVisible();
    await expect(aggregateRow.getByTestId("conwip-readout")).toHaveText(
      `2 / ${totalCap}`,
    );
    await expect(aggregateRow).toContainText("29%");
    await expect(
      aggregateRow.getByRole("link", { name: /In Flight/ }),
    ).toHaveAttribute("href", "/issues?status=in_progress,awaiting_review");
    await expect(
      aggregateRow.getByRole("link", { name: /Held by Human Merge/ }),
    ).toHaveAttribute("href", "/issues?status=awaiting_human_merge");
    await expect(
      aggregateRow.getByTestId("conwip-escalated-link"),
    ).toHaveAttribute("href", "/issues?status=escalated");
    await expect(
      aggregateRow.getByTestId("conwip-escalated-link"),
    ).toContainText("Outside CONWIP");

    const alphaConwipRow = conwipBar.getByTestId(`conwip-repo-${REPO_ALPHA}`);
    await expect(alphaConwipRow.getByTestId("conwip-readout")).toHaveText(
      `1 / ${CONWIP_CAP_ALPHA}`,
    );
    await expect(alphaConwipRow).toContainText("25%");

    const betaConwipRow = conwipBar.getByTestId(`conwip-repo-${REPO_BETA}`);
    await expect(betaConwipRow.getByTestId("conwip-readout")).toHaveText(
      `1 / ${CONWIP_CAP_BETA}`,
    );
    await expect(betaConwipRow).toContainText("33%");

    const conwipSvg = aggregateRow.locator('svg[role="img"]');
    await expect(conwipSvg).toBeVisible();
    expect(await conwipSvg.locator("rect").count()).toBeGreaterThanOrEqual(4);

    // Band 2, Chart 1: ThroughputBarChart (Hour/Day/Week toggle + inspector)
    await expect(page.getByTestId("throughput-total-merged")).toContainText(
      "2 merged PRs",
    );
    await expect(page.getByTestId("throughput-autonomous-pill")).toContainText(
      "1 autonomous",
    );
    await expect(page.getByTestId("throughput-human-pill")).toContainText(
      "1 human-merged",
    );

    const throughputSvg = page.locator(
      'svg[role="group"][aria-label*="Merged PR throughput stacked bar chart"]',
    );
    await expect(throughputSvg).toBeVisible();

    const unitSelector = page.getByRole("group", {
      name: "Throughput time unit",
    });
    const hourButton = unitSelector.getByRole("button", {
      name: "Hour",
      exact: true,
    });
    const dayButton = unitSelector.getByRole("button", {
      name: "Day",
      exact: true,
    });
    const weekButton = unitSelector.getByRole("button", {
      name: "Week",
      exact: true,
    });

    await expect(hourButton).toHaveAttribute("aria-pressed", "true");
    await expect(page).not.toHaveURL(/[?&]bucket=/);

    await dayButton.click();
    await expect(page).toHaveURL(/[?&]bucket=day/);
    await expect(dayButton).toHaveAttribute("aria-pressed", "true");
    await expect(throughputSvg).toBeVisible();
    await expect(page.getByTestId("throughput-autonomous-pill")).toContainText(
      "1 autonomous",
    );
    await expect(page.getByTestId("throughput-human-pill")).toContainText(
      "1 human-merged",
    );

    await weekButton.click();
    await expect(page).toHaveURL(/[?&]bucket=week/);
    await expect(weekButton).toHaveAttribute("aria-pressed", "true");
    await expect(throughputSvg).toBeVisible();

    await hourButton.click();
    await expect(page).not.toHaveURL(/[?&]bucket=/);
    await expect(hourButton).toHaveAttribute("aria-pressed", "true");
    await expect(throughputSvg).toBeVisible();

    const mergedBucketTarget = throughputSvg.locator(
      '[data-testid^="throughput-bucket-"][aria-label*="2 merged (1 autonomous, 1 human-merged)"]',
    );
    await expect(mergedBucketTarget).toHaveCount(1);
    await mergedBucketTarget.click();
    await expect(mergedBucketTarget).toHaveAttribute("aria-pressed", "true");
    const throughputInspector = page.getByTestId("throughput-inspector");
    await expect(throughputInspector).toContainText("Total 2");
    await expect(throughputInspector).toContainText("Autonomous 1");
    await expect(throughputInspector).toContainText("Human-merged 1");

    // Band 2, Chart 2: 8-bucket Option A stacked phase-wait bar + Rework sub-attribution
    const phaseWaitSvg = page.locator(
      'svg[role="img"][aria-label*="8-bucket additive mean phase-wait breakdown"]',
    );
    await expect(phaseWaitSvg).toBeVisible();
    expect(await phaseWaitSvg.locator("rect").count()).toBeGreaterThanOrEqual(
      8,
    );

    const phaseWaitLegend = page.locator('ul[aria-label="Phase-wait legend"]');
    const legendButtons = phaseWaitLegend.locator("button");
    await expect(legendButtons).toHaveCount(8);

    const reworkLegendButton = phaseWaitLegend.getByRole("button", {
      name: /^Rework/,
    });
    await reworkLegendButton.click();
    await expect(page.getByTestId("phase-wait-inspector")).toContainText(
      "Rework",
    );
    await expect(page.getByTestId("phase-wait-inspector")).toContainText(
      "Mean",
    );
    const reworkSubAttribution = page.getByTestId(
      "phase-wait-rework-subattribution",
    );
    await expect(reworkSubAttribution).toBeVisible();
    await expect(reworkSubAttribution).toContainText("Execution");
    await expect(reworkSubAttribution).toContainText("CI");
    await expect(reworkSubAttribution).toContainText("Review queue");

    // Band 3: Rolling CI Baselines (and confirm retired Command Baselines & Backlog Lock Health are absent)
    await expect(
      page.getByRole("heading", { name: "Rolling CI Baselines" }),
    ).toBeVisible();
    await expect(
      page.getByRole("heading", { name: "Rolling Command Baselines" }),
    ).toHaveCount(0);
    await expect(page.getByText(COMMAND_FINGERPRINT)).toHaveCount(0);
    await expect(
      page.getByRole("heading", { name: "Backlog Lock Health" }),
    ).toHaveCount(0);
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
    await assertZeroSvgTextElements(page, "/kpis charts");
    await guards.assertClean("/kpis charts");

    // Band 1 click-through: Escalated badge navigates to /issues?status=escalated
    await aggregateRow.getByTestId("conwip-escalated-link").click();
    await expect(page).toHaveURL(/\/issues\?status=escalated$/);
    await expect(page.getByLabel("Lifecycle status")).toHaveValue("escalated");
    await expect(
      page.getByRole("link", { name: `#${ISSUE_ALPHA_ESCALATED}` }),
    ).toBeVisible();
    await expect(
      page.getByRole("link", { name: `#${ISSUE_ALPHA_MERGED}` }),
    ).toHaveCount(0);

    // Chart 4: /issues/101?repo=octo%2Falpha: horizontal PhaseGanttTimeline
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
      'svg[role="group"][aria-label*="Horizontal wall-clock phase-span timeline"]',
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

    const ganttInspector = ganttContainer.getByTestId("phase-gantt-inspector");
    const reviewRow = ganttContainer
      .getByTestId(/^gantt-table-row-/)
      .filter({ hasText: AGENT_BEATRIZ })
      .first();
    const rowTop = () =>
      reviewRow.evaluate(
        (row) => row.getBoundingClientRect().top + window.scrollY,
      );
    const initialTop = await rowTop();
    await reviewRow.hover();
    await expect(ganttInspector).toContainText(AGENT_BEATRIZ);
    expect(await rowTop()).toBe(initialTop);
    await reviewRow.click();
    await expect(reviewRow.getByRole("button")).toHaveAttribute(
      "aria-pressed",
      "true",
    );
    expect(await rowTop()).toBe(initialTop);

    // Click a phase span bar and verify docked HTML inspector updates.
    const firstBar = ganttSvg.getByRole("button", { name: /^Span #1:/ });
    await firstBar.click();
    await expect(ganttInspector).toContainText("Span #1");
    await expect(firstBar).toHaveAttribute("aria-pressed", "true");
    await firstBar.press("Space");
    await expect(firstBar).toHaveAttribute("aria-pressed", "false");
    expect(await rowTop()).toBe(initialTop);

    await assertZeroInlineStyleAttributes(page, "/issues/101 Gantt chart");
    await assertZeroSvgTextElements(page, "/issues/101 Gantt chart");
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

    // 5. Carry ?repo=octo/beta to /kpis (Factory Metrics) and verify Band 1-3 repo scoping
    //    (including ADR 0018 simplified CI Baselines when only PR samples exist)
    await expect(primaryNav.getByRole("link", { name: "Backlog" })).toHaveCount(
      0,
    );
    await primaryNav.getByRole("link", { name: "Factory Metrics" }).click();
    await expect(page).toHaveURL(/\/kpis\?.*repo=octo(%2F|\/)beta/);
    await expect(
      page.getByRole("heading", { level: 1, name: "Factory Metrics" }),
    ).toBeVisible();
    await expect(page.getByTestId("kpi-merged-prs")).toContainText("1");
    await expect(
      page
        .getByTestId(`conwip-repo-${REPO_BETA}`)
        .getByTestId("conwip-readout"),
    ).toHaveText(`1 / ${CONWIP_CAP_BETA}`);
    await expect(page.getByTestId("conwip-aggregate")).toHaveCount(0);
    await expect(page.getByTestId("throughput-autonomous-pill")).toContainText(
      "1 autonomous",
    );
    await expect(page.getByTestId("throughput-human-pill")).toContainText(
      "0 human-merged",
    );
    await expect(
      page.getByRole("columnheader", { name: "Duration (p50 / p90)" }),
    ).toBeVisible();
    await expect(
      page.getByRole("columnheader", { name: "Samples (n)" }),
    ).toBeVisible();
    await expect(
      page.getByRole("columnheader", { name: "Post-merge main (p50 / p90)" }),
    ).toHaveCount(0);
    await expect(
      page.getByRole("columnheader", { name: "p50 delta" }),
    ).toHaveCount(0);

    // 6. Reset to All repositories and confirm cross-repo aggregate returns
    await repoSelect.selectOption("");
    await expect(page).not.toHaveURL(/[?&]repo=/);
    await expect(page.getByTestId("kpi-merged-prs")).toContainText("2");
    await expect(
      page.getByTestId("conwip-aggregate").getByTestId("conwip-readout"),
    ).toHaveText(`2 / ${CONWIP_CAP_ALPHA + CONWIP_CAP_BETA}`);
    await expect(page.getByTestId("throughput-autonomous-pill")).toContainText(
      "1 autonomous",
    );
    await expect(page.getByTestId("throughput-human-pill")).toContainText(
      "1 human-merged",
    );
    await expect(
      page.getByRole("columnheader", { name: "Post-merge main (p50 / p90)" }),
    ).toBeVisible();
    await expect(
      page.getByRole("columnheader", { name: "p50 delta" }),
    ).toBeVisible();

    await assertZeroInlineStyleAttributes(page, "repository scoping /kpis");
    await assertZeroSvgTextElements(page, "repository scoping /kpis");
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
            page
              .getByTestId("conwip-capacity-bar")
              .locator('svg[role="img"]')
              .first(),
          ).toBeVisible();
          await expect(
            page.locator(
              'svg[role="group"][aria-label*="Merged PR throughput stacked bar chart"]',
            ),
          ).toBeVisible();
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
          await expect(
            page.getByRole("heading", { name: "Rolling Command Baselines" }),
          ).toHaveCount(0);
          await expect(
            page.getByRole("heading", { name: "Backlog Lock Health" }),
          ).toHaveCount(0);
        }

        if (route.path.startsWith("/issues/")) {
          await expect(page.getByTestId("phase-gantt-timeline")).toBeVisible();
        }

        await assertZeroInlineStyleAttributes(
          page,
          `${colorScheme} ${route.name}`,
        );
        await assertZeroSvgTextElements(page, `${colorScheme} ${route.name}`);
        await guards.assertClean(`${colorScheme} ${route.name}`);
      }
    }

    expect(
      backgroundByScheme.light,
      "Expected distinct computed light and dark background colors",
    ).not.toBe(backgroundByScheme.dark);
  });
});
