---
title: Webapp Agent Guide
description: Workspace map, quality gates, Playwright E2E testing, security invariants, and SVG visualization rules for coding agents working in webapp/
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
  - csp
estimated_reading_time: 4
---

## Workspace overview

`webapp/` contains Fabrica's strictly read-only Observability Web UI, built as a client-rendered **React 19 + TypeScript 6.0 + Vite 8** single-page application per [ADR 0008](../docs/adrs/0008-observability-web-ui-and-dashboard.md) and [ADR 0009](../docs/adrs/0009-webapp-implementation-architecture.md). Compiled static assets in `webapp/dist/` are embedded into `fabrica-telemetry-api` at build time; there is no Node.js runtime or SSR server in production.

| Path                   | Contents                                                                                 |
|------------------------|------------------------------------------------------------------------------------------|
| `package.json`         | Exact pinned dependencies (`save-exact=true`), Node.js 26 LTS pin, and npm scripts       |
| `.npmrc`               | Supply-chain guardrails (`save-exact=true`, `engine-strict=true`, `ignore-scripts=true`) |
| `tsconfig.json`        | Strict TypeScript 6.0 configuration (`noEmit`, `noUncheckedIndexedAccess`, etc.)         |
| `vite.config.ts`       | Vite 8 + `vite-css-modules` build config and `127.0.0.1:5180` `/v1` loopback dev proxy   |
| `vitest.config.ts`     | Vitest 5 (`jsdom` + Testing Library) unit and component test configuration               |
| `playwright.config.ts` | Playwright Chromium E2E configuration launching embedded `fabrica-telemetry-api`         |
| `.oxlintrc.json`       | Oxlint 1 + `oxlint-tsgolint` type-aware lint and CSP/XSS security rules                  |
| `.prettierignore`      | Excludes generated API schemas, build artifacts, lockfile, and Markdown (`*.md`)         |
| `e2e/`                 | Real-browser Playwright E2E harness, SQLite fixture seeder, and `*.spec.ts` suites       |
| `src/api/`             | OpenAPI generated schema (`generated/schema.d.ts`) and typed `openapi-fetch` client      |
| `src/styles/`          | Semantic CSS custom property tokens (`tokens.css`) supporting `prefers-color-scheme`     |
| `src/App.tsx`          | Root application shell and client-side `react-router` route tree                         |
| `src/test/setup.ts`    | Shared Vitest setup registering `@testing-library/jest-dom/vitest` matchers              |

## Validation commands

Run all local quality gates from `webapp/` before committing changes:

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
* **macOS `copilot --sandbox` (Seatbelt) limitation:** Automated agents running on macOS under `copilot --sandbox` (Seatbelt) cannot launch local Chromium (`MachPortRendezvousServer` permission denied). Do **not** escalate E2E or `@axe-core/playwright` tasks as `implementation_blocked` due to Seatbelt Chromium launch failures—instead, verify formatting, linting, typechecking, unit tests, and builds locally with `./tools/check`, push the branch with the new or updated specs, and rely on the CI `webapp-e2e` job plus Stage 5b `ci_fix` (and its uploaded `playwright-e2e-artifacts` on failure) for real-browser verification.

## Security and CSP invariants

Every production UI response ships under [ADR 0008](../docs/adrs/0008-observability-web-ui-and-dashboard.md)'s strict Content Security Policy (`default-src 'none'; script-src 'self'; style-src 'self'; ...`).

* **No inline styles:** Style exclusively with colocated CSS Modules (`*.module.css`) and CSS custom properties defined in `src/styles/tokens.css`. Never add CSS-in-JS libraries, `<style>` tags, or JSX `style={{ ... }}` attributes (banned by Oxlint `react/forbid-dom-props` and `react/forbid-component-props`).
* **Text-only untrusted rendering:** Render all GitHub and telemetry fields (issue/PR titles, labels, actor logins, error strings) as React JSX text nodes. `dangerouslySetInnerHTML`, `innerHTML`, `eval`, and `new Function` are banned by Oxlint.
* **Percent-encoded `[bot]` routes:** Always encode `{agent}` path segments with `encodeURIComponent(agent)` when building links or API requests so `[bot]` suffixes round-trip safely.
* **No client-side secrets:** Never store tokens in `localStorage`/`sessionStorage` or attach credentials to query strings.

## SVG visualization rules

All charts and timelines (stacked phase-wait bars, Gantt phase-span timelines, and baseline sparklines) must follow these rules:

* **Keep `<svg>` strictly geometric:** Render only geometric primitives (`<rect>`, `<line>`, `<path>`, marker lines) and native `<title>` elements inside `<svg>`. Emit zero inline `style="..."` attributes so `style-src 'self'` holds without `'unsafe-inline'`; drive fills, strokes, and focus rings via CSS Module classes and `tokens.css` variables.
* **Render chrome and data readouts in HTML + CSS Modules:** Build legends, axis labels, docked hover-or-focus inspectors, and companion accessible data tables in semantic HTML styled with CSS Modules rather than cramming text layout or floating tooltips into SVG.
* **Enforce minimum visible and focusable widths:** Clamp very short timeline spans to a minimum rendered/interactive width so sub-second stages remain visible, clickable, and keyboard-focusable without overlapping adjacent segments.
* **Pure-math scale helpers only:** Start with small pure TypeScript geometry helpers; if scale, domain, or tick math grows beyond simple helpers, pure-math `d3-scale` / `d3-time` packages are permitted. Never introduce DOM-mutating or inline-style chart frameworks (such as Chart.js, ECharts, Recharts, or `d3-selection`).
