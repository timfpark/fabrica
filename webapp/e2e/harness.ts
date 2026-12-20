import { expect } from "@playwright/test";
import type { Page, Response } from "@playwright/test";

export interface CspViolationRecord {
  readonly violatedDirective: string;
  readonly effectiveDirective: string;
  readonly blockedURI: string;
  readonly sourceFile: string;
  readonly lineNumber: number;
  readonly columnNumber: number;
  readonly disposition: string;
}

declare global {
  interface Window {
    fabricaReportCspViolation?: (record: CspViolationRecord) => Promise<void>;
    fabricaFlushCspViolations?: () => Promise<void>;
  }
}

export interface AssertCleanOptions {
  readonly allowedConsoleErrors?: ReadonlyArray<RegExp>;
}

export interface BrowserGuards {
  readonly consoleErrors: Array<string>;
  readonly pageErrors: Array<string>;
  getCspViolations(): Promise<ReadonlyArray<CspViolationRecord>>;
  assertClean(context?: string, options?: AssertCleanOptions): Promise<void>;
}

/**
 * Installs document-level `securitypolicyviolation`, console error, and uncaught
 * page error listeners before any navigation occurs. CSP violations are reported
 * to the test process via `page.exposeBinding` so captured records survive full
 * page navigations and reloads.
 */
export async function attachBrowserGuards(page: Page): Promise<BrowserGuards> {
  const consoleErrors: Array<string> = [];
  const pageErrors: Array<string> = [];
  const cspViolations: Array<CspViolationRecord> = [];

  await page.exposeBinding(
    "fabricaReportCspViolation",
    (_source, record: CspViolationRecord) => {
      cspViolations.push(record);
    },
  );

  await page.addInitScript(() => {
    const pendingReports: Array<Promise<void>> = [];
    window.fabricaFlushCspViolations = async () => {
      while (pendingReports.length > 0) {
        const batch = pendingReports.splice(0, pendingReports.length);
        await Promise.all(batch);
      }
    };

    document.addEventListener("securitypolicyviolation", (event) => {
      const report = window.fabricaReportCspViolation?.({
        violatedDirective: event.violatedDirective,
        effectiveDirective: event.effectiveDirective,
        blockedURI: event.blockedURI,
        sourceFile: event.sourceFile,
        lineNumber: event.lineNumber,
        columnNumber: event.columnNumber,
        disposition: event.disposition,
      });
      if (report !== undefined) {
        pendingReports.push(report.catch(() => undefined));
      }
    });
  });

  page.on("console", (msg) => {
    if (msg.type() === "error") {
      consoleErrors.push(msg.text());
    }
  });

  page.on("pageerror", (err) => {
    pageErrors.push(err.message);
  });

  async function getCspViolations(): Promise<
    ReadonlyArray<CspViolationRecord>
  > {
    await page.evaluate(async () => {
      await window.fabricaFlushCspViolations?.();
    });
    return [...cspViolations];
  }

  async function assertClean(
    context = "page",
    options?: AssertCleanOptions,
  ): Promise<void> {
    const violations = await getCspViolations();
    expect(
      violations,
      `Expected zero CSP securitypolicyviolation events on ${context}`,
    ).toEqual([]);
    expect(
      pageErrors,
      `Expected zero uncaught page errors on ${context}`,
    ).toEqual([]);
    const allowedPatterns = options?.allowedConsoleErrors ?? [];
    const unexpectedConsoleErrors =
      allowedPatterns.length === 0
        ? consoleErrors
        : consoleErrors.filter(
            (message) =>
              !allowedPatterns.some((pattern) => pattern.test(message)),
          );
    expect(
      unexpectedConsoleErrors,
      `Expected zero unexpected console error messages on ${context}`,
    ).toEqual([]);
  }

  return {
    consoleErrors,
    pageErrors,
    getCspViolations,
    assertClean,
  };
}

/**
 * Asserts that an embedded UI document response carries ADR 0008's strict CSP
 * (`default-src 'none'`, `script-src 'self'`, `style-src 'self'`).
 */
export function assertStrictUiCspHeader(
  response: Response | null,
  routeLabel: string,
): void {
  expect(
    response,
    `Expected HTTP response when loading ${routeLabel}`,
  ).not.toBeNull();
  expect(
    response?.status(),
    `Expected HTTP 200 on ${routeLabel} (verify fabrica-telemetry-api was built with default embed-ui feature)`,
  ).toBe(200);

  const csp = response?.headers()["content-security-policy"] ?? "";
  expect(csp, `Expected strict CSP header on ${routeLabel}`).toContain(
    "default-src 'none'",
  );
  expect(csp, `Expected script-src 'self' on ${routeLabel}`).toContain(
    "script-src 'self'",
  );
  expect(csp, `Expected style-src 'self' on ${routeLabel}`).toContain(
    "style-src 'self'",
  );
}

/**
 * Verifies zero inline `style` attributes appear anywhere in the rendered DOM,
 * preserving ADR 0008's `style-src 'self'` invariant without `'unsafe-inline'`.
 */
export async function assertZeroInlineStyleAttributes(
  page: Page,
  context: string,
): Promise<void> {
  const inlineStyleCount = await page.locator("[style]").count();
  expect(
    inlineStyleCount,
    `Expected zero inline style attributes on ${context}`,
  ).toBe(0);
}

/**
 * Verifies zero `<text>` elements appear inside any rendered `<svg>`,
 * enforcing ADR 0009/0018 strictly geometric SVG charts with HTML chrome.
 */
export async function assertZeroSvgTextElements(
  page: Page,
  context: string,
): Promise<void> {
  const svgTextCount = await page.locator("svg text").count();
  expect(svgTextCount, `Expected zero SVG <text> elements on ${context}`).toBe(
    0,
  );
}
