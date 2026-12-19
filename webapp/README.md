---
title: Fabrica Observability Webapp
description: Setup, local development proxy, scripts, and architecture guide for the Fabrica Observability Web UI
author: Tim Park
ms.date: 2026-12-18
ms.topic: reference
keywords:
  - webapp
  - observability
  - react
  - vite
  - typescript
estimated_reading_time: 2
---

## Overview

`webapp/` is the client-rendered **React 19 + TypeScript 6.0 + Vite 8** single-page application for Fabrica's strictly read-only Observability Web UI, designed in [ADR 0008](../docs/adrs/0008-observability-web-ui-and-dashboard.md) and [ADR 0009](../docs/adrs/0009-webapp-implementation-architecture.md).

Production builds compile static assets to `webapp/dist/`, which `fabrica-telemetry-api` embeds and serves directly without a Node.js runtime.

## Prerequisites

* **Node.js `26.13.1`** (enforced via `engines.node` in `package.json` and `engine-strict=true` in `.npmrc`).
* **npm** bundled with Node.js 26 LTS (`ignore-scripts=true` and `save-exact=true` are enforced by `.npmrc`).

## Quickstart

```bash
cd webapp
npm ci
npm run dev
```

The Vite dev server binds strictly to `http://127.0.0.1:5180` (`strictPort: true`) and proxies all `/v1` requests (REST JSON and Server-Sent Events) directly to `http://127.0.0.1:${FABRICA_TELEMETRY_PORT:-8080}` without path rewriting or CORS headers.

To point the dev proxy at a non-default local telemetry API port:

```bash
FABRICA_TELEMETRY_PORT=8090 npm run dev
```

## Scripts

| Command                    | Purpose                                                                         |
|----------------------------|---------------------------------------------------------------------------------|
| `npm run dev`              | Start Vite dev server on `127.0.0.1:5180` with same-origin `/v1` proxy          |
| `npm run build`            | Build production static bundle to `webapp/dist/`                                |
| `npm run preview`          | Preview the built `webapp/dist/` bundle on `127.0.0.1:5180`                     |
| `npm run api:generate`     | Regenerate `src/api/generated/schema.d.ts` from `openapi.json`                  |
| `npm run api:check`        | Verify `src/api/generated/schema.d.ts` matches `openapi.json` without edits     |
| `npm run format`           | Format source and config files with Prettier 3                                  |
| `npm run format:check`     | Verify Prettier formatting without modifying files                              |
| `npm run lint`             | Run Oxlint 1 + `oxlint-tsgolint` (`--type-aware --deny-warnings`)               |
| `npm run typecheck`        | Run TypeScript 6.0 type checking (`tsc --noEmit`)                               |
| `npm run test`             | Run Vitest 5 unit and component tests (`jsdom` + Testing Library)               |
| `npm run test:e2e:install` | Install the pinned Playwright Chromium browser binary (`ignore-scripts=true`)   |
| `npm run test:e2e`         | Run all Playwright real-browser E2E tests (including WCAG 2.1 AA accessibility) |
| `npm run test:e2e:a11y`    | Run only the `@axe-core/playwright` WCAG 2.1 AA light/dark accessibility audit  |

## Browser E2E tests (Playwright)

`webapp/playwright.config.ts` launches a local `fabrica-telemetry-api` instance serving the embedded `webapp/dist/` bundle on an ephemeral loopback port against a fresh, deterministically seeded multi-repo SQLite database (`webapp/e2e/seedFixture.ts`).

Because `webapp/.npmrc` sets `ignore-scripts=true`, Playwright browser binaries are not downloaded automatically during `npm ci`. Install Chromium explicitly once per machine or container:

```bash
cd webapp
npm ci
npm run test:e2e:install
```

On Linux hosts missing Chromium system libraries, use `npx playwright install --with-deps chromium` from `webapp/` instead of `npm run test:e2e:install`.

Before running the Playwright suite, build the production SPA bundle and compile `fabrica-telemetry-api` with the default `embed-ui` Cargo feature so the binary embeds the latest `webapp/dist/` assets:

```bash
# From the repository root
(cd webapp && npm run build)
cargo build -p fabrica-telemetry-api --features embed-ui --locked

# Run the full browser E2E suite (includes WCAG 2.1 AA accessibility specs)
cd webapp
npm run test:e2e

# Or run one spec
npm run test:e2e -- e2e/csp-navigation-scoping.spec.ts

# Or run only the @axe-core/playwright WCAG 2.1 AA light/dark accessibility suite
npm run test:e2e:a11y
```

* Set `FABRICA_TELEMETRY_API_BIN=/path/to/fabrica-telemetry-api` to test a specific prebuilt binary instead of auto-discovering `target/debug/` or `target/release/`.
* Set `PLAYWRIGHT_BROWSERS_PATH` if you need to cache Chromium in a custom directory.
* `./tools/check` runs Vitest, not Playwright. The separate [CI](../.github/workflows/ci.yml) `webapp-e2e` job runs the full Chromium suite on PRs targeting `main` and pushes to `main`.
* On failure, inspect traces and screenshots in `webapp/test-results/` (`npx playwright show-trace <trace.zip>`) and the HTML report in `webapp/playwright-report/`. CI uploads both directories as `playwright-e2e-artifacts`.
* If macOS Seatbelt prevents Chromium launching under `copilot --sandbox` (`MachPortRendezvousServer` permission denied), follow the [managed-stage browser guidance](./AGENTS.md#browser-e2e-tests-playwright). Report the local limitation separately from test failures; CI runs the browser checks.

## Factory Metrics trends

Open `/kpis?window=90d&bucket=month&rolling=7d` to compare autonomous productivity with raw delivery throughput. The shell defaults to 24 hours. Choose 24h, 7d, 30d, 90d or custom RFC 3339 bounds. Presets advance on refresh; custom bounds stay fixed. The URL carries the repository, agent, window, UTC bucket and trailing view across tabs that support those filters.

* **Autonomous productivity** divides verified autonomous merges by measured agent-hours in the same interval, including reviews and unfinished work but not idle or wait time. Two merges in four agent-hours and four in eight both yield 0.50. At agent scope this measures contributions, not rank. Mixed execution cannot be attributed to a unique model.
* **Delivery Throughput** keeps the autonomous/human split per elapsed hour, day or week. Both charts support up to 366 buckets. Productivity uses an exclusive end and a 90-day maximum. Raw throughput includes the end instant and uses a coarser unit if needed. Calendar months start on the first and apply only to productivity; raw delivery then shows weeks starting Monday.
* **Unsmoothed** shows each bucket. **Trailing 7 days** and **Trailing 30 days** use the API's totals and exposure at each bucket end, not the average of rates. A short lookback, missing coverage or zero measured hours leaves a gap. Zero merges with measured hours is a point. Hollow points mark clipped buckets or fewer than ten classified merges. Narrow a truncated query rather than interpreting it as zero.
* Point at a bucket or move the slider with the arrow keys, Home or End. Expand the data table or open full-window or period contributors to inspect merges, activity and exclusions. Pages stay pinned to the selected bounds and evidence revision. See [Active throughput](../docs/operations.md#active-throughput) for the clocks and coverage rules.

## Architecture and conventions

* Fleet shows the server-selected escalation separately from agent health, current work and last error. **Needs attention** stays visible while outstanding. **Status unknown** does not confirm a blocker. **Resolved** shows the resolution age for 15 minutes from `resolved_at`, not from page load or reconnect. Without a valid resolution time, Fleet reports the time as unavailable and starts no countdown.
* Use **Show outstanding handoffs** on a Fleet card to see all outstanding work for that repository and triggering agent, newest first. Expand or collapse with Enter or Space. Only expanded cards request `/v1/fleet/escalations`. **Load more handoffs** adds the next page. Fleet refreshes and matching live updates restart the list at the first page.
* The total includes PR-only handoffs. A handoff with both an issue and a PR counts once. **View outstanding issues only** appears when at least one handoff has an issue. It carries the repository, agent and time window to Issues. Other filters can change the results, and the Fleet list has no time limit.
* **View escalation on GitHub** opens the matching diagnostic comment. If unavailable, use the original GitHub issue or PR link and timestamp to find the discussion. Fleet never substitutes the active task.
* On Issues, **Escalation > Outstanding** sets `?escalation=outstanding`. It defaults to all statuses, respects explicit status, repository, participant, role and time filters, and requests matching pages from the server. **Clear filters** restores the usual Merged default without changing global filters. See [work-level escalations](../crates/fabrica-telemetry/README.md#work-level-escalations).
* **Issues > Issue Summary > Stage 7 follow-ups** distinguishes pending work, measured proposals (including zero), skipped or failed discovery and missing evidence. Compare proposals with successful filings and open the linked GitHub issues to inspect partial results. Older traces can have filings without a proposal count.
* **Factory Metrics > Quality, Cost & CI Health > Stage 7 follow-ups** uses the server's repository, agent and completion window, not the Issues page or current labels. Proposal rates and zero shares use measured checks. Filing rates use parents with measured filings, which can include older records. Missing denominators show as unavailable. See [how to compare delivery windows](../docs/operations.md#inspecting-stage-7-follow-ups).
* See [webapp/AGENTS.md](./AGENTS.md) for CSP/XSS invariants, CSS Modules theming (`src/styles/tokens.css`), and SVG visualization rules.
* See [ADR 0008](../docs/adrs/0008-observability-web-ui-and-dashboard.md) for SSE/polling and security headers. [ADR 0018](../docs/adrs/0018-factory-metrics-view-and-backlog-retirement.md) retired the Backlog view: [the router](./src/App.tsx) redirects `/backlog` to Factory Metrics (`/kpis`) with valid global filters.
* See [ADR 0009](../docs/adrs/0009-webapp-implementation-architecture.md) for the frontend stack, OpenAPI client generation roadmap, and `rust-embed` hosting architecture.
