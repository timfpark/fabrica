---
title: Webapp Agent Guide
description: Workspace map, quality gates, Playwright E2E testing, security and link invariants, scope-keyed state, and SVG ARIA rules for coding agents working in webapp/
author: Tim Park
ms.date: 2026-12-14
ms.topic: reference
keywords:
  - agents
  - webapp
  - react
  - vite
  - typescript
  - oxlint
  - playwright
  - e2e
  - svg
  - aria
  - csp
estimated_reading_time: 5
---

## Workspace overview

`webapp/` contains Fabrica's strictly read-only Observability Web UI, built as a client-rendered **React 19 + TypeScript 6.0 + Vite 8** single-page application per [ADR 0008](../docs/adrs/0008-observability-web-ui-and-dashboard.md) and [ADR 0009](../docs/adrs/0009-webapp-implementation-architecture.md). Compiled static assets in `webapp/dist/` are embedded into `fabrica-telemetry-api` at build time; there is no Node.js runtime or SSR server in production.

| Path                   | Contents                                                                                                                                                     |
|------------------------|--------------------------------------------------------------------------------------------------------------------------------------------------------------|
| `package.json`         | Exact pinned dependencies (`save-exact=true`), Node.js 26 LTS pin, and npm scripts                                                                           |
| `.npmrc`               | Supply-chain guardrails (`save-exact=true`, `engine-strict=true`, `ignore-scripts=true`)                                                                     |
| `tsconfig.json`        | Strict TypeScript 6.0 configuration (`noEmit`, `noUncheckedIndexedAccess`, etc.)                                                                             |
| `vite.config.ts`       | Vite 8 + `vite-css-modules` build config and `127.0.0.1:5180` `/v1` loopback dev proxy                                                                       |
| `vitest.config.ts`     | Vitest 5 (`jsdom` + Testing Library) unit and component test configuration                                                                                   |
| `playwright.config.ts` | Playwright Chromium E2E configuration launching embedded `fabrica-telemetry-api`                                                                             |
| `.oxlintrc.json`       | Oxlint 1 + `oxlint-tsgolint` type-aware lint and CSP/XSS security rules                                                                                      |
| `.prettierignore`      | Excludes generated API schemas, build artifacts, lockfile, and Markdown (`*.md`)                                                                             |
| `e2e/`                 | Real-browser Playwright E2E harness, SQLite fixture seeder, and `*.spec.ts` suites                                                                           |
| `src/api/`             | OpenAPI generated schema (`generated/schema.d.ts`), typed `openapi-fetch` client (`client.ts`), and SSE stream controller (`stream.ts`)                      |
| `src/shell/`           | Shared layout and URL-synchronized scope shell (`AppShell`, `ShellContext`/`useShell`, `TopNavBar`, `FilterToolbar`, `StalenessBanner`, `useShellTelemetry`) |
| `src/components/`      | Reusable UI primitives (`Panel`, `KeyValueList`, `DataTable`, `StatusPill`, `RepoBadge`, `StateNotice`, `ExternalGitHubLink`) via `index.ts`                 |
| `src/charts/`          | Strict-CSP geometric SVG visualizations (`PhaseWaitStackedBar`, `PhaseGanttTimeline`, `TrendSparkline`) and pure-math geometry helpers                       |
| `src/lib/`             | Validated GitHub URLs (`githubLinks.ts`), internal routes (`routes.ts`), URL filters (`filters.ts`), formatting (`format.ts`), `cx.ts`, `useElapsedTimer.ts` |
| `src/pages/`           | Dashboard route views (`fleet/`, `agents/`, `kpis/`, `issues/`, `backlog/`)                                                                                  |
| `src/styles/`          | Semantic CSS custom property tokens (`tokens.css`) supporting `prefers-color-scheme`                                                                         |
| `src/App.tsx`          | Root `ShellProvider` wrapper and client-side `react-router` route tree                                                                                       |
| `src/test/setup.ts`    | Shared Vitest setup registering `@testing-library/jest-dom/vitest` matchers                                                                                  |

## Validation commands

Follow the root [execution mode](../AGENTS.md#execution-mode). The validation and browser commands below are for interactive development and managed implementation or repair, not read-only stages. Run all local quality gates from `webapp/` before committing changes:

```bash
npm ci
npm run api:check
npm run format:check
npm run lint
npm run typecheck
npm run test
npm run build
```

* Keep `webapp/.npmrc` free of internal-only `registry=` overrides so GitHub-hosted CI runners resolve packages against the public npm registry; devcontainers and local environments inherit proxy feeds from `/etc/npmrc` or user npm config.
* When updating `package-lock.json`, keep `resolved` URLs pointed at `https://registry.npmjs.org/` and verify Linux `x64` optional native binaries remain present so `npm ci` works across macOS and Linux CI hosts.
* `npm run lint` runs `oxlint --type-aware --deny-warnings`; `npm run typecheck` (`tsc --noEmit`) remains the sole authority for TypeScript type checking.
* Markdown files in `webapp/` are validated by repository `./tools/check` (`.markdownlint.json` + YAML frontmatter) and excluded from Prettier.

## Browser E2E tests (Playwright)

`webapp/playwright.config.ts` runs real-browser Chromium tests (`webapp/e2e/**/*.spec.ts`) against a local `fabrica-telemetry-api` binary serving the embedded `webapp/dist/` bundle on an ephemeral loopback port backed by a deterministically seeded multi-repo SQLite fixture (`webapp/e2e/seedFixture.ts`).

Because `webapp/.npmrc` enforces `ignore-scripts=true`, Playwright browser binaries are not downloaded during `npm ci`. Install Chromium explicitly once per machine or container:

```bash
cd webapp
npm ci
npm run test:e2e:install # runs: npx playwright install chromium
```

On Linux containers or CI runners missing Chromium system libraries, install OS dependencies alongside the browser binary:

```bash
cd webapp
npx playwright install --with-deps chromium
```

Before invoking the E2E suite, build `webapp/dist/` and compile `fabrica-telemetry-api` with `--features embed-ui` (enabled by default) so the binary embeds the latest static assets:

```bash
# From the repository root
(cd webapp && npm run build)
cargo build -p fabrica-telemetry-api --features embed-ui

# Run all Playwright E2E specs (or pass a single spec path, e.g. npm run test:e2e -- e2e/csp-navigation-scoping.spec.ts)
cd webapp
npm run test:e2e
```

* Set `FABRICA_TELEMETRY_API_BIN=/path/to/fabrica-telemetry-api` to target a specific binary instead of auto-discovering `target/debug/` or `target/release/`.
* Set `PLAYWRIGHT_BROWSERS_PATH` to reuse a shared browser cache directory.
* `./tools/check` intentionally runs only fast Vitest unit/component tests (`npm run test`) and does not invoke browser E2E tests. The dedicated `webapp-e2e` job in `.github/workflows/ci.yml` executes the full `webapp/` Playwright E2E suite on pull requests and pushes to `main`.
* On failure, Playwright retains traces and screenshots under `webapp/test-results/` and an HTML report under `webapp/playwright-report/` (inspect traces with `npx playwright show-trace <trace.zip>`). In CI, the `webapp-e2e` job uploads both directories as the `playwright-e2e-artifacts` failure artifact.
* **macOS `copilot --sandbox` (Seatbelt) limitation:** If Seatbelt prevents Chromium from launching (`MachPortRendezvousServer` permission denied), do **not** mark E2E or `@axe-core/playwright` work as `implementation_blocked` for that reason alone. Verify formatting, linting, typechecking, unit tests, and builds locally with `./tools/check`. Interactive contributors publish normally; managed implementation or repair stages commit new or updated specs locally and leave publishing to the outer runner. CI runs the specs in `webapp-e2e` and uploads `playwright-e2e-artifacts` on failure for Stage 5b `ci_fix`.

## Security and CSP invariants

Every production UI response ships under [ADR 0008](../docs/adrs/0008-observability-web-ui-and-dashboard.md)'s strict Content Security Policy (`default-src 'none'; script-src 'self'; style-src 'self'; ...`).

* **No inline styles:** Style exclusively with colocated CSS Modules (`*.module.css`) and CSS custom properties defined in `src/styles/tokens.css`. Never add CSS-in-JS libraries, `<style>` tags, or JSX `style={{ ... }}` attributes (banned by Oxlint `react/forbid-dom-props` and `react/forbid-component-props`).
* **Text-only untrusted rendering:** Render all GitHub and telemetry fields (issue/PR titles, labels, actor logins, error strings) as React JSX text nodes. `dangerouslySetInnerHTML`, `innerHTML`, `eval`, and `new Function` are banned by Oxlint.
* **Validated external GitHub links:** Build every external GitHub link through `ExternalGitHubLink` (`src/components/ExternalGitHubLink.tsx`) or `buildGitHubRepoUrl` / `buildGitHubIssueUrl` / `buildGitHubPullRequestUrl` in `webapp/src/lib/githubLinks.ts`. Never pass raw telemetry URLs or hand-built `https://github.com/...` strings to `<a href>`.
* **Internal navigation & percent-encoded `[bot]` routes:** Construct internal route and tab URLs with `buildAgentPath`, `buildIssuePath`, and `buildTabHref` from `webapp/src/lib/routes.ts` rather than hand-rolling path or query strings. Always encode `{agent}` path segments with `encodeURIComponent(agent)` (handled by `buildAgentPath` for routes and required for API requests) so `[bot]` suffixes round-trip safely while preserving URL filter scope.
* **No client-side secrets:** Never store tokens in `localStorage`/`sessionStorage` or attach credentials to query strings.

## UI primitives and visual consistency

Views should compose the shared shell and component primitives rather than duplicating styling or layout chrome:

* **Consume `src/shell/` for layout and scope:** Read active URL-synchronized filters, time bounds, fleet telemetry, and SSE refresh hooks via `useShell()` (`src/shell/ShellContext.tsx`) instead of re-parsing `URLSearchParams` or managing duplicate health/fleet fetches.
* **Reuse `src/components/` primitives:** Import `Panel`, `KeyValueList`, `DataTable` (with `dataTableClasses`), `StatusPill`, `RepoBadge`, `StateNotice`, and `ExternalGitHubLink` from `src/components/index.ts` instead of creating one-off cards, tables, badges, or empty/error banners.
* **Use `src/styles/tokens.css` semantic tokens:** Preserve the Better Stack-inspired design system across obsidian-slate dark mode and cool-neutral light mode (`prefers-color-scheme`), `1px` hairline borders (`--color-border`, `--color-border-subtle`), `tabular-nums` alignment for numeric and monospaced columns (`dataTableClasses.numeric` / `dataTableClasses.mono` or `font-variant-numeric: tabular-nums`), and zero inline styles.

## Route and filter-scoped async state

Views that fetch remote telemetry data must prevent stale payloads or pagination cursors from leaking across route or filter transitions:

* **Single scope-keyed state object:** Store fetched entity/list data, pagination cursors (`nextCursor`), `notFound`, and `errorMessage` in a single React state object keyed by the active route and filter scope (`key`, matching `src/pages/issues/IssueDetailPage.tsx`, `src/pages/issues/IssuesPage.tsx`, and `src/pages/agents/AgentDetailPage.tsx`). Guard async writes with a monotonic request sequence counter and mount flag so out-of-order responses from superseded scopes are ignored.
* **Preserve prior data only on same-scope refresh errors:** When a fetch fails with a network or non-`404` HTTP error, retain prior rendered data **only** if `prev !== null && prev.key === targetKey` (same-scope background refresh). On any cross-scope transition or HTTP `404` response, immediately clear stale payloads and pagination cursors so prior-scope data is never displayed under the new scope.
* **Cross-scope `404`/error Vitest regression tests:** Every route- or filter-scoped page must include Vitest regression tests proving that switching from a loaded scope to a scope returning `404` or an HTTP/network error clears previously loaded payloads and pagination cursors (see `src/pages/issues/IssueDetailPage.test.tsx`).

## SVG visualization rules

All charts and timelines (stacked phase-wait bars, Gantt phase-span timelines, and baseline sparklines) must follow these rules:

* **Keep `<svg>` strictly geometric:** Render only geometric primitives (`<rect>`, `<line>`, `<path>`, `<polygon>`, marker lines) and native `<title>` elements inside `<svg>`. Emit zero inline `style="..."` attributes so `style-src 'self'` holds without `'unsafe-inline'`; drive fills, strokes, and focus rings via CSS Module classes and `tokens.css` variables.
* **Render chrome and data readouts in HTML + CSS Modules:** Build legends, axis labels, docked hover-or-focus inspectors, and companion accessible data tables in semantic HTML styled with CSS Modules rather than cramming text layout or floating tooltips into SVG.
* **Accessible ARIA patterns for interactive SVG charts:** Never place `tabIndex` or interactive controls inside `<svg role="img">` (`role="img"` implies `children presentational: true`, stripping descendant interactive semantics for assistive technology and failing `@axe-core/playwright`). Prefer keeping `<svg role="img" aria-label="...">` non-focusable (with pointer hover/click and native `<title>` elements) and exposing keyboard navigation, focus, and selection/pinning via companion semantic HTML `<button>` / keyboard controls paired with an `aria-live="polite"` HTML inspector (matching `PhaseWaitStackedBar`, `PhaseGanttTimeline`, and `TrendSparkline`). Alternatively, when individual geometric SVG elements must be directly focusable, use `<svg role="group" aria-label="...">` (never `role="img"`) with `role="button"`, `tabIndex={0}`, `aria-label`, and `aria-pressed` (plus `Enter`/`Space` handling) on the focusable geometric elements.
* **Enforce minimum visible and focusable widths:** Clamp very short timeline spans to a minimum rendered/interactive width so sub-second stages remain visible, clickable, and keyboard-focusable without overlapping adjacent segments.
* **Pure-math scale helpers only:** Start with small pure TypeScript geometry helpers; if scale, domain, or tick math grows beyond simple helpers, pure-math `d3-scale` / `d3-time` packages are permitted. Never introduce DOM-mutating or inline-style chart frameworks (such as Chart.js, ECharts, Recharts, or `d3-selection`).
