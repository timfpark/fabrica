---
title: "ADR 0009: Webapp Implementation Architecture, Frontend Toolchain, and API Client Strategy"
description: Defines the React 19, TypeScript 6, and Vite 8 frontend architecture, OpenAPI 3.1 typed client generation, embedded static asset serving, CSP-compliant styling and SVG visualization strategy, and CI/release validation for Fabrica's Observability Web UI
author: Tim Park
ms.date: 2026-12-13
ms.topic: concept
subsystems:
  - observability
  - deploy
  - repo
keywords:
  - adr
  - webapp
  - react
  - vite
  - typescript
  - openapi
  - rust-embed
  - oxlint
  - vitest
  - csp
estimated_reading_time: 12
---

## Decision summary

* Status: Accepted (2026-12-12); completes the webapp implementation decisions deferred by [ADR 0008](./0008-observability-web-ui-and-dashboard.md) (`#60`), amends [ADR 0005](./0005-outer-runner-runtime-packaging-and-adoption.md) (expands `.devcontainer/` Node.js LTS from Markdown linting to also building and testing `webapp/`), and amends [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md) (adds deterministic OpenAPI 3.1.0 specification emission to `crates/fabrica-telemetry-api`); amended 2026-12-13 to align public-CI `webapp/.npmrc` and portable lockfile rules, codify strict-CSP geometric-SVG + HTML-chrome visualizations and interactive ARIA/focus invariants, require URL-as-source-of-truth scope-keyed client state and rolling time-window recomputation, and document the `UiAssetSource` boundary and split headless/`rust-embed-ui` CI topology.
* Subsystems: `observability`, `deploy`, `repo`
* **Frontend stack, client state, and workspace layout:** Build `webapp/` at the repository root as a client-rendered **React 19 + TypeScript 6.0** single-page application bundled to static assets (`webapp/dist/`) with **Vite 8** (`@vitejs/plugin-react` 6, Rolldown/Oxc) and `react-router` (library mode, no SSR server). Treat URL search parameters (`?repo=`, `?agent=`, `?window=`, `?from=`, `?to=`) managed by the two-tier `AppShell` and `ShellContext` as the canonical filter source of truth; key page async state, cursors, and live tails by active route + filter scope, and recompute rolling preset `timeBounds` (`24h`, `7d`, `30d`) on refresh, poll, and SSE reconnect. Pin Node.js to the active LTS line in `webapp/package.json` (`engines.node`), `.devcontainer/devcontainer.json`, and CI; enforce `webapp/.npmrc` with `save-exact=true`, `engine-strict=true`, and `ignore-scripts=true` while intentionally omitting internal-only `registry=` overrides so public CI resolves against `https://registry.npmjs.org/` and `webapp/package-lock.json` stays portable across macOS and Linux `x64` hosts.
* **API contract typing and client generation:** Emit a deterministic **OpenAPI 3.1.0** document at `crates/fabrica-telemetry-api/openapi.json` (via `utoipa` covering all [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md) `/v1/*` routes and named SSE event component schemas). Generate a single committed TypeScript contract file (`webapp/src/api/generated/schema.d.ts`) via `openapi-typescript` and perform all REST calls through `webapp/src/api/client.ts` using `openapi-fetch` with same-origin paths; enforce freshness of both `openapi.json` and `schema.d.ts` in `./tools/check`.
* **Asset embedding, routing, and local dev proxy:** Define a `UiAssetSource` port trait in `crates/fabrica-telemetry` and inject the `rust-embed` implementation from `crates/fabrica-telemetry-api` behind the default `embed-ui` Cargo feature (guarded by `build.rs`, keeping single-binary and Node-free OCI deployment), honoring `--no-ui` / `FABRICA_TELEMETRY_UI_ENABLED=false` at runtime. Serve `/assets/*` with immutable cache headers, serve SPA fallback (`index.html`, `Cache-Control: no-cache`) for non-`/v1/*` routes (preserving RFC 3986 percent-encoded `[bot]` segments such as `/agents/octo-agent-alejandro%5Bbot%5D`), and attach [ADR 0008](./0008-observability-web-ui-and-dashboard.md)'s strict CSP and security headers to every UI response. Locally, bind Vite's dev server to `127.0.0.1:5180` (`strictPort`) and proxy `/v1` (REST and SSE) to `http://127.0.0.1:${FABRICA_TELEMETRY_PORT:-8080}` without path rewriting or CORS.
* **Styling, visualizations, and XSS/CSP invariants:** Style exclusively with **CSS Modules** (`*.module.css`) and semantic CSS custom properties (`prefers-color-scheme` light/dark theming) with zero runtime CSS-in-JS and zero inline `<style>` or `style="..."` attributes, preserving `style-src 'self'`. Render 7-bucket stacked phase-wait bars, horizontal Gantt phase-span timelines, and baseline sparklines using a **strict-CSP geometric-SVG + HTML-chrome architecture**: `<svg>` contains only geometric primitives and native `<title>` (zero SVG `<text>`, zero inline `style`), computed by pure TypeScript geometry helpers (`phaseWaitGeometry`, `sparklineGeometry`, `phaseGanttGeometry` with iterative minimum-width dynamic-range compression), while legends, axes, docked hover/focus/click inspectors, and companion accessible data tables live in semantic HTML + CSS Modules with explicit interactive ARIA and keyboard-focus invariants. Enforce text-only rendering of untrusted GitHub/telemetry payloads and centralized validated GitHub URL helpers.
* **Testing, linting, and CI/release validation:** Enforce Prettier 3 (excluding Markdown and generated files), Oxlint 1 with `oxlint-tsgolint` (`--type-aware --deny-warnings`), `tsc --noEmit`, Vitest 5 (`jsdom` + React Testing Library), and `vite build` in `./tools/check` (with `--skip-webapp` for split CI jobs) and `.github/workflows/ci.yml` (running `rust-clippy` and `rust-test` headlessly with `--no-default-features` in parallel with `webapp`, uploading `webapp/dist/` as the `webapp-dist` artifact, and verifying embedded serving in a dedicated `rust-embed-ui` job); add a Node.js frontend build stage to `deploy/Dockerfile.telemetry` and a shared `build-webapp` artifact job to `.github/workflows/release.yml`, with Playwright + `axe-core` browser/accessibility tests as a follow-up gate.

## Context

[ADR 0008](./0008-observability-web-ui-and-dashboard.md) defines **what** Fabrica's strictly read-only Observability Web UI must deliver across its five operator views—Live Agent Fleet (`/`), Agent Activity & Cross-Repo Drill-Down (`/agents` and `/agents/{agent}`), Engineering System KPIs & Baselines (`/kpis`), Life-of-an-Issue Trace Drill-Down (`/issues` and `/issues/{n}`), and Backlog & CONWIP Visibility (`/backlog`)—consuming [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md)'s `/v1/*` JSON endpoints and `GET /v1/stream/events` SSE stream (with optional `repo`, `agent`, and `role` filters plus percent-encoded `[bot]` path segments). It also fixes strict security invariants (`Content-Security-Policy: default-src 'none'; script-src 'self'; style-src 'self'; ...`, XSS-safe text rendering, reverse-proxy `FABRICA_TELEMETRY_READ_TOKEN` injection, no query-string tokens or `localStorage` secrets) and single-binary / minimal OCI container packaging (`ghcr.io/<owner>/fabrica-telemetry-api`).

Because the dashboard is expected to evolve substantially—adding richer interactive timelines, multi-repo/cross-agent diagnostics, and future Phase 2 ledger/outbox views—and will be implemented and maintained largely by autonomous coding agents, **how** the web application is structured, typed, built, embedded, and verified is a consequential architectural choice.

Prior art from an earlier repository (evaluated from the archived `0003-webapp-architecture.md` reference before removal) demonstrated a fast, low-dependency pattern using React 19, Vite 8 (Rolldown/Oxc), TypeScript 6.0, `openapi-typescript` + `openapi-fetch`, a loopback SSE-capable Vite dev proxy (`127.0.0.1:5180`), and Rust-speed Oxlint + Vitest + Prettier gates installed with `ignore-scripts=true` through the Microsoft npm feed proxy. This ADR adapts and extends that foundation to Fabrica's specific requirements: embedded static asset serving in `crates/fabrica-telemetry-api`, `--no-ui` opt-out, strict `style-src 'self'` CSP compliance for custom charts/timelines, percent-encoded `[bot]` routing, and multi-arch release packaging.

## Decisions

### 1. Frontend stack, build tooling, and workspace layout

#### Client-rendered SPA in `webapp/`

Fabrica builds the Observability Web UI as a **client-rendered React 19 + TypeScript 6.0 single-page application** in a top-level `webapp/` directory, compiled to static files in `webapp/dist/` using **Vite 8** (`@vitejs/plugin-react` 6):

* **No frontend server runtime:** Do not introduce SSR, React Server Components, or a Node.js production server. `fabrica-telemetry-api` remains the sole HTTP server in production.
* **Client-side routing:** Use `react-router` in declarative library mode (not framework/SSR mode) to handle deep-linkable URLs (`/`, `/agents`, `/agents/:agent`, `/kpis`, `/issues`, `/issues/:issueNumber`, `/backlog`) and URL search parameters (`?repo=`, `?agent=`, `?window=`, `?from=`, `?to=`, `?status=`, `?role=`).
* **Workspace layout:**
  * `webapp/AGENTS.md` and `webapp/README.md` document frontend conventions and local commands for contributors and agents.
  * `webapp/src/api/generated/schema.d.ts` is committed and freshness-checked; `webapp/dist/` and `webapp/node_modules/` are gitignored.
  * `webapp/package-lock.json` is committed so `npm ci` is deterministic across local machines, devcontainers, CI, and container builds.

#### URL-as-source-of-truth filter state, scope-keyed async state, and rolling time windows

* **Canonical URL filter state:** URL search parameters (`?repo=`, `?agent=`, `?window=`, `?from=`, `?to=`, plus view-specific query parameters such as `?status=` and `?role=`) are the single canonical source of truth for global and per-view filters. The two-tier `AppShell` (`TopNavBar`, `FilterToolbar`, `StalenessBanner`) and shared `ShellContext` (`webapp/src/shell/ShellContext.tsx`, `webapp/src/lib/filters.ts`) parse, validate, and serialize these parameters so every filtered view is directly deep-linkable and survives browser reload or back/forward navigation.
* **Scope-keyed async state, cursors, and live tails:** Every React Router page MUST key fetched async data, pagination cursors, and bounded live event tails by the active route + filter scope (for example `pathname`, `repo`, `agent`, active time window, and view-specific query parameters). When the route or filter scope changes, pages MUST clear or re-filter stale-scope data immediately (never displaying previous-scope rows, KPIs, or live events under newly selected filter controls) and discard out-of-order responses from superseded requests via abort signals or request sequence guards.
* **Rolling preset time-window recomputation:** Preset time windows (`24h`, `7d`, `30d`) represent rolling lookback windows rather than static snapshots frozen at initial mount. `ShellContext` and page fetch handlers MUST recompute `timeBounds` (via `resolveTimeBounds`) on every manual refresh, polling cycle, and SSE reconnect/resync so newly ingested telemetry enters the active window, while explicit custom ranges (`?from=` + `?to=`) remain pinned until the operator changes them.

#### Node.js runtime and npm supply-chain hygiene

* **Pinned Node.js LTS:** Pin `engines.node` in `webapp/package.json` to the exact Node.js 26 LTS version pinned in `.devcontainer/devcontainer.json` and `.github/workflows/ci.yml` / `.github/workflows/release.yml`, upgrading all three together. This amends [ADR 0005](./0005-outer-runner-runtime-packaging-and-adoption.md), expanding `.devcontainer/`'s existing Node.js LTS installation from Markdown linting alone to also building and testing `webapp/`.
* **Strict, public-CI-compatible `webapp/.npmrc`:**
  * `save-exact=true` (every direct dependency uses an exact version)
  * `engine-strict=true` (fail fast if Node.js does not match `engines.node`)
  * `ignore-scripts=true` (prevent arbitrary package install scripts; if a future dependency requires an explicit build step, document it in `webapp/AGENTS.md` and invoke it explicitly rather than enabling install scripts globally)
  * **No internal-only `registry=` override:** `webapp/.npmrc` intentionally omits `registry=https://packagefeedproxy.microsoft.io/npm/` so GitHub-hosted `ubuntu-latest` CI runners resolve packages against the public npm registry (`https://registry.npmjs.org/`). Devcontainers and local environments inherit internal proxy feeds from `/etc/npmrc` or user-level npm configuration.
* **Portable `webapp/package-lock.json`:** Keep all `resolved` URLs pointed at `https://registry.npmjs.org/` and preserve Linux `x64` optional native binaries (such as Rolldown, Oxc, Oxlint, and Lightning CSS platform packages) whenever updating dependencies so `npm ci` works deterministically across macOS developer machines and Linux CI hosts under `ignore-scripts=true`.

#### TypeScript 6.0 configuration

* Use **TypeScript 6.0** (`tsc --noEmit` over application code, tests, and config files) with strict settings: `strict`, `noUncheckedIndexedAccess`, `exactOptionalPropertyTypes`, `verbatimModuleSyntax`, `moduleResolution: "bundler"`, and `jsx: "react-jsx"`.
* Avoid options deprecated in TypeScript 6.0 so the configuration carries cleanly to TypeScript 7 (which `oxlint-tsgolint` already uses internally).
* Include an npm `overrides` entry (`"openapi-typescript": { "typescript": "$typescript" }`) in `webapp/package.json` while `openapi-typescript` still declares a `^5.x` TypeScript peer range, and remove it once `openapi-typescript` (or its replacement) supports TypeScript 6/7 natively.

### 2. API contract typing and client generation

#### Deterministic OpenAPI 3.1.0 emission from Rust

To prevent silent DTO or query-parameter drift between `crates/fabrica-telemetry-api` and `webapp/`, `crates/fabrica-telemetry-api` emits a deterministic **OpenAPI 3.1.0 JSON** specification committed at `crates/fabrica-telemetry-api/openapi.json`:

* **Crate-boundary preservation:** Per [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md) and `.github/instructions/rust.instructions.md`, `fabrica-core` remains a pure, I/O-free **Contract** crate with zero HTTP transport dependencies. Schema derivation (`utoipa::ToSchema`) is gated behind an optional `openapi` Cargo feature on `fabrica-core` (compile-time derive metadata only) or defined on the HTTP response DTOs in `crates/fabrica-telemetry` / `crates/fabrica-telemetry-api`.
* **Complete Phase 1 `/v1/*` coverage:** `openapi.json` documents every [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md) read-only route—`GET /v1/health`, `GET /v1/fleet/agents`, `GET /v1/agents`, `GET /v1/agents/{agent}/activity`, `GET /v1/kpis/summary`, `GET /v1/issues`, `GET /v1/issues/{issue_number}/timeline`, `GET /v1/reviews/effectiveness`, `GET /v1/locks/health`, `GET /v1/baselines/commands`, `GET /v1/baselines/ci`, and `GET /v1/stream/events`—including optional `repo`, `agent`, `role`, `status`, `from`, `to`, `limit`, and `cursor` parameters and named `components.schemas` entries for SSE event payloads (`fleet.updated`, `lifecycle.updated`, `telemetry.event`, `stream.heartbeat`, `stream.resync_required`).
* **Freshness check:** `fabrica-telemetry-api openapi` (or a dedicated Cargo integration test in `crates/fabrica-telemetry-api/tests/`) verifies that committed `crates/fabrica-telemetry-api/openapi.json` matches the live router specification byte-for-byte.

#### Generated TypeScript types and `openapi-fetch` client

* **Single generated contract file:** `npm run api:generate` runs `openapi-typescript` against `../crates/fabrica-telemetry-api/openapi.json` to emit `webapp/src/api/generated/schema.d.ts` deterministically.
* **Non-writing staleness check:** `npm run api:check` runs `openapi-typescript --check` without modifying files and exits non-zero with a clear message naming `webapp/src/api/generated/schema.d.ts` and `npm run api:generate` on drift.
* **Centralized REST client (`webapp/src/api/client.ts`):** One handwritten module instantiates `openapi-fetch` with a same-origin base URL (`""` / `window.location.origin`) and resolves `globalThis.fetch` on each call so Vitest tests can stub `fetch` cleanly. All components and hooks call `/v1/*` exclusively through this module.
* **Typed SSE and live-sync controller (`webapp/src/api/stream.ts`):** Connects via native `EventSource` to same-origin `/v1/stream/events` (never attaching query-string tokens), decodes JSON payloads into the exported component types from `schema.d.ts` with defensive error handling, and encapsulates [ADR 0008](./0008-observability-web-ui-and-dashboard.md)'s hydrate-then-stream lifecycle (`Last-Event-ID`, `stream.resync_required` snapshot recovery, 45s keep-alive watchdog, bounded exponential backoff with jitter, 3-failure degradation to 15s/60s REST polling, and `document.visibilityState` background-tab throttling).
* **No heavy runtime REST validators:** Because `fabrica-telemetry-api` and `webapp/` ship from one repository and pass the same OpenAPI freshness and router-conformance gate, REST responses are not re-validated at runtime (avoiding redundant schema bundles).

### 3. Asset hosting, embedding, and local development workflow

#### Embedded static assets and `UiAssetSource` boundary

To preserve [ADR 0008](./0008-observability-web-ui-and-dashboard.md)'s single-binary distribution, minimal non-root OCI image, and clean crate-layering without introducing a separate web server or Node.js runtime in production:

* **`UiAssetSource` port boundary:** `crates/fabrica-telemetry` (**Implementation**) defines the `UiAssetSource` port trait (`crates/fabrica-telemetry/src/ui.rs`) and owns static asset lookup, MIME/cache header logic, SPA fallback routing, and [ADR 0008](./0008-observability-web-ui-and-dashboard.md) security headers. `crates/fabrica-telemetry-api` (**Binary**) injects the concrete `rust-embed` implementation at the composition root. This keeps `fabrica-telemetry` decoupled from compiled frontend artifacts so HTTP routing and CSP tests run headlessly against in-memory test doubles.
* **Compile-time embedding (`embed-ui` feature + `build.rs` guard):** `crates/fabrica-telemetry-api` embeds `webapp/dist/` at compile time behind a default `embed-ui` Cargo feature using `rust-embed`. `crates/fabrica-telemetry-api/build.rs` emits recursive `cargo:rerun-if-changed` directives over `webapp/dist/` and fails fast when `CARGO_FEATURE_EMBED_UI` is set and `webapp/dist/index.html` is missing, preventing an empty UI from ever being packaged silently; headless/API-only Rust builds and tests pass `--no-default-features`.
* **Runtime opt-out (`--no-ui`):** Passing `--no-ui` or setting `FABRICA_TELEMETRY_UI_ENABLED=false` disables UI asset and SPA fallback handlers at runtime, returning `404 Not Found` for non-`/v1/*` routes while keeping `/v1/*` JSON and SSE endpoints active.

#### Cache busting, security headers, and SPA fallback routing

* **Cache headers:**
  * Vite-hashed assets under `/assets/*` are served with `Cache-Control: public, max-age=31536000, immutable`.
  * `index.html` and SPA fallback responses are served with `Cache-Control: no-cache` so operators receive updated bundles immediately after binary or container upgrades.
* **Security headers on every UI response:** Attach [ADR 0008](./0008-observability-web-ui-and-dashboard.md)'s exact header set (`Content-Security-Policy: default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data:; connect-src 'self'; font-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'`, `X-Content-Type-Options: nosniff`, `Referrer-Policy: no-referrer`, and `Permissions-Policy: camera=(), microphone=(), geolocation=()`).
* **Deterministic route separation and percent-encoded `[bot]` paths:**
  * Requests under `/v1/*` are handled exclusively by the API router and **never** fall back to `index.html` (unknown `/v1/*` paths return JSON `404 Not Found`).
  * Missing static asset paths under `/assets/*` (or unknown file extensions such as `.js`, `.css`, `.map`) return `404 Not Found` rather than `index.html`.
  * All other `GET`/`HEAD` paths (`/`, `/agents`, `/agents/{agent}`, `/kpis`, `/issues`, `/issues/{n}`, `/backlog`) return embedded `index.html` with `200 OK`, preserving the raw path and query string for client-side routing.
  * Every UI link builder and API call helper encodes `{agent}` path segments with `encodeURIComponent(agent)` (producing `/agents/octo-agent-alejandro%5Bbot%5D` and `/v1/agents/octo-agent-alejandro%5Bbot%5D/activity`) so `[bot]` brackets round-trip safely through browsers, reverse proxies, and Axum/HTTP routers.

#### Local development server and loopback SSE proxy

* **Loopback dev server (`127.0.0.1:5180`):** Vite binds to `127.0.0.1:5180` with `strictPort: true` (avoiding collisions with Vite's default `5173` used by other local tools and keeping distinct from `fabrica-telemetry-api`'s default `127.0.0.1:8080`). `.devcontainer/devcontainer.json` forwards `5180` and `8080`.
* **Same-origin `/v1` proxy (REST + SSE):** Vite proxies `/v1` directly to `http://127.0.0.1:${FABRICA_TELEMETRY_PORT:-8080}` without path rewriting, using the IPv4 literal `127.0.0.1` (preventing `localhost` -> `::1` resolution mismatches) and a non-`VITE_`-prefixed environment variable so backend addresses never enter the browser bundle. Because Vite proxies `/v1/stream/events` without buffering and serves the app and API from one origin, `fabrica-telemetry-api` requires **no CORS layer**.

### 4. Styling, visualization, and security-invariant alignment

#### CSP-safe styling (`style-src 'self'`)

* **CSS Modules + CSS custom properties:** Component styles live in colocated `*.module.css` files (typed via `vite-css-modules`) backed by semantic design tokens in `webapp/src/styles/tokens.css` supporting responsive light/dark operator themes via `@media (prefers-color-scheme: dark)`.
* **Zero inline styles or runtime style injection:** Do not use CSS-in-JS libraries (Emotion, styled-components, MUI) or JSX `style={{ ... }}` attributes. Every color, spacing, layout, and chart class compiles into Vite's static `.css` bundle, upholding [ADR 0008](./0008-observability-web-ui-and-dashboard.md)'s `style-src 'self'` CSP without `'unsafe-inline'` or per-request nonces.

#### Strict-CSP geometric-SVG + HTML-chrome visualizations

* **Strictly geometric `<svg>` elements:** Render all visualizations—the **7-bucket stacked phase-wait bar** (with orthogonal `rework_ms` callout), the **horizontal wall-clock Gantt phase-span timeline** (highlighting human pauses and multi-agent handoffs), and **rolling command/CI baseline sparklines**—using strictly geometric SVG primitives (`<rect>`, `<line>`, `<path>`, `<circle>` / marker shapes) and native `<title>` elements with **zero SVG `<text>`** and **zero inline `style="..."` attributes**. Presentation coordinates use SVG attributes (`x`, `y`, `width`, `height`, `d`, `viewBox`), while fills, strokes, hover highlights, and focus rings are driven exclusively by CSS Module classes and `tokens.css` variables so `style-src 'self'` holds without `'unsafe-inline'`.
* **Pure TypeScript geometry helpers:** Compute chart coordinates, proportions, ticks, and paths in pure, unit-tested TypeScript modules under `webapp/src/charts/`—`phaseWaitGeometry.ts`, `sparklineGeometry.ts`, and `phaseGanttGeometry.ts` (using iterative minimum-width dynamic-range compression so sub-second spans remain visible, clickable, and keyboard-focusable without overlapping adjacent segments). If scale, domain, or tick math grows beyond simple helpers, pure-math `d3-scale` / `d3-time` packages are permitted; never introduce DOM-mutating or inline-style chart frameworks (Chart.js, ECharts, Recharts, or `d3-selection`).
* **Semantic HTML + CSS Modules chrome:** Render legends, axis labels, docked hover/focus/click inspectors (`aria-live="polite"`), and companion accessible data tables (`DataTable`) in semantic HTML styled with CSS Modules rather than laying out text or floating tooltips inside `<svg>`.
* **Interactive SVG accessibility and keyboard focus invariants:**
  * Separate non-interactive summary graphics (`<svg role="img" aria-label="...">`, where keyboard selection lives in HTML legend buttons and companion data tables) from interactive `<svg>` elements containing focusable child controls: whenever child SVG elements carry `tabIndex={0}`, `role="button"`, or `aria-pressed`, do **not** put `role="img"` on the ancestor `<svg>` (which hides interactive descendants from assistive technology); instead use a container role such as `role="group"` with `aria-label` or expose equivalent keyboard-focusable controls in semantic HTML chrome.
  * Every interactive segment, span, or sample point MUST support keyboard focus and activation (`Enter`/`Space` to pin or toggle inspection, with a clear unpin action), render a visible `:focus-visible` outline via CSS Modules, maintain minimum visible and focusable widths for short spans, and test deterministically under Vitest + `jsdom`.

#### XSS and untrusted-data enforcement

* **Text-only rendering:** Rely on React JSX text escaping for all GitHub and telemetry fields (issue/PR titles, labels, actor logins, `last_error`). Ban `dangerouslySetInnerHTML`, `innerHTML`, `eval`, `new Function`, and JSX `style` props via Oxlint rules and automated tests.
* **Validated external GitHub links (`webapp/src/lib/githubLinks.ts`):** Construct external GitHub links exclusively from validated `owner/repo` regex matches (`^[A-Za-z0-9._-]+/[A-Za-z0-9._-]+$`) and positive integer issue/PR numbers (`https://github.com/<owner>/<repo>/issues/<n>` and `https://github.com/<owner>/<repo>/pull/<p>`), always rendering `target="_blank" rel="noopener noreferrer"` and never passing raw telemetry URLs to `href`.

### 5. Testing, linting, and CI/release validation

#### Local quality toolchain (`webapp/`)

* **Linting:** **Oxlint 1** with type-aware rules via `oxlint-tsgolint` (`--type-aware --deny-warnings`), enabling `typescript`, `react`, `jsx-a11y`, `import`, and `vitest` plugins (`correctness` and `suspicious` as errors, React Hooks rules, `typescript/no-floating-promises`, `react/no-danger`, and `react/react-in-jsx-scope` disabled for `react-jsx`). `tsc` remains the sole authority for type checking (do not pass `--type-check` to Oxlint).
* **Formatting:** **Prettier 3** with default options. `webapp/.prettierignore` excludes `src/api/generated/` and `*.md` so `.markdownlint.json` remains the sole Markdown authority across the repository.
* **Unit and component tests:** **Vitest 5** (`vitest run`) with `jsdom` and `@testing-library/react`, colocated as `*.test.ts` / `*.test.tsx` in `webapp/src/`. Tests stub `globalThis.fetch` and `EventSource` with zero network access, covering the SSE/polling state machine, percent-encoded `[bot]` routes, XSS/link helpers, SVG chart calculations, and all five dashboard views.
* **Browser E2E and accessibility tests (follow-up):** Add **Playwright** + `@axe-core/playwright` in a dedicated browser-test suite once views are implemented, verifying real-browser CSP compliance (zero `securitypolicyviolation` events), live SSE streaming against `fabrica-telemetry-api`, and WCAG 2.1 AA accessibility.

#### `./tools/check`, CI, container, and release pipeline integration

* **`./tools/check`:** Once `webapp/package.json` is added, extend `./tools/check` with a `webapp` phase (skippable via `--skip-webapp` for split CI jobs, mirroring `--skip-rust`) executing after the Rust/OpenAPI phase:

  ```bash
  npm ci
  npm run api:check
  npm run format:check
  npm run lint
  npm run typecheck
  npm run test
  npm run build
  ```

  Missing `node`/`npm` or a mismatched Node.js version fails fast as a prerequisite error. Do **not** run `npm audit` in the deterministic commit gate (it depends on external network/advisory rate limits); rely on GitHub Dependabot alerts and exact pinned dependencies.
* **`.github/workflows/ci.yml` (split headless/`rust-embed-ui` topology):** Run `check` (`./tools/check --skip-rust --skip-webapp`), `webapp` (pinned Node.js LTS, npm cache, `npm ci --no-audit --no-fund`, `api:check`, `format:check`, `lint`, `typecheck`, `test`, `build`, uploading `webapp/dist/` as the `webapp-dist` artifact), `rust-fmt`, `rust-clippy`, and `rust-test` in parallel. Both `rust-clippy` and `rust-test` compile and test the workspace headlessly (`--no-default-features --locked`) so Rust CI is never blocked on Node.js frontend builds. A dedicated `rust-embed-ui` job (`needs: [webapp]`) downloads `webapp-dist` into `webapp/dist/` and runs `cargo clippy -p fabrica-telemetry-api --all-targets --locked -- -D warnings` and `cargo test -p fabrica-telemetry-api --locked` to verify `openapi.json` freshness and embedded-UI serving (`embed-ui`, `--no-ui`, CSP headers, SPA fallback, `/v1/*` JSON 404s).
* **`deploy/Dockerfile.telemetry`:** Add a `node:<pinned-lts>-slim` builder stage running `npm ci && npm run build` in `webapp/`, copy `webapp/dist/` into the Rust builder stage prior to `cargo build --release --locked -p fabrica-telemetry-api`, and keep the final non-root runtime stage completely free of Node.js, npm, `git`, `gh`, `copilot`, `curl`, and `wget`.
* **`.github/workflows/release.yml`:** Add a `build-webapp` job that builds `webapp/dist/` once and uploads it as an artifact consumed by both `build-binaries` (all four static targets: `linux-x86_64`, `linux-aarch64`, `darwin-arm64`, `darwin-x86_64`) and `publish-oci` (`deploy/Dockerfile.telemetry` multi-arch `linux/amd64` and `linux/arm64`), guaranteeing identical embedded UI assets across static binaries and OCI images.

## Alternatives considered

| Option                                                   | Trade-offs and reason not selected                                                                                                                                                                     |
|----------------------------------------------------------|--------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| **Build-free native ES2022 + inline SVG SPA**            | Avoids Node.js build tooling, but forfeits compile-time OpenAPI type safety, JSX auto-escaping, and component testing—degrading reliability as five interactive views and Phase 2 screens evolve.      |
| **Server-rendered HTML / HTMX inside Rust**              | Couples UI presentation into Rust templates and complicates client-side 1s ticking stage timers, bounded 100-event live tails, interactive Gantt filtering, and typed frontend component testing.      |
| **Separate frontend container / static web server**      | Adds an extra container, deployment artifact, and reverse-proxy/CORS surface for small local pools when `rust-embed` preserves single-binary and single-container simplicity.                          |
| **Preact / Svelte / Solid or SSR meta-frameworks**       | Smaller agent/contributor training corpus than React 19 (for Preact/Svelte/Solid) or unnecessary server runtimes duplicating `fabrica-telemetry-api` (for Next.js, React Router framework, TanStack).  |
| **Handwritten TypeScript API DTOs / `hey-api` / `Kubb`** | Handwritten DTOs risk silent drift across 11+ `/v1/*` routes; `hey-api` has pre-1.0 churn; `Orval`/`Kubb` generate larger per-operation code surfaces; OpenAPI Generator requires a JVM.               |
| **ESLint 10 + `typescript-eslint` / Biome 2**            | ESLint requires 6+ aligned packages and lacks ESLint 10 `jsx-a11y` support; Biome's type-aware rules are less exact than `oxlint-tsgolint` and diverge subtly from Prettier formatting.                |
| **Charting libraries (Chart.js, ECharts, Recharts)**     | Frequently inject inline `style="..."` attributes that violate `style-src 'self'`, add large dependencies, and are heavier than needed for three well-defined SVG chart primitives.                    |

## Consequences

### Positive outcomes

* **End-to-end compile-time contract safety:** Changes to `crates/fabrica-telemetry-api` routes or DTOs surface immediately as a single-file diff in `openapi.json` and `webapp/src/api/generated/schema.d.ts`, blocking silent UI breakage in `./tools/check` and CI.
* **Single-binary and Node-free production deployment:** Embedding `webapp/dist/` via `rust-embed` preserves [ADR 0008](./0008-observability-web-ui-and-dashboard.md)'s static release binaries and minimal non-root OCI image while supporting `--no-ui` for headless deployments.
* **Fast, agent-friendly local feedback loop:** Rust-backed Vite 8 (Rolldown/Oxc) and Oxlint keep `webapp/` build and type-aware lint times sub-second, while the loopback `/v1` proxy eliminates CORS configuration during development.
* **Mechanically enforced CSP and XSS posture:** CSS Modules, pure SVG charts, Oxlint rules, and validated GitHub link helpers enforce `style-src 'self'` and untrusted-payload safety by construction rather than convention alone.

### Trade-offs and risks

* **Node.js build dependency in CI and releases:** Building `fabrica-telemetry-api` with embedded UI requires Node.js at build time (already present in `.devcontainer/` and `ci.yml` for Markdown linting), though `--no-default-features` keeps headless Rust-only iteration unblocked.
* **Dual TypeScript versions during TS 6 -> TS 7 transition:** `tsc` and `openapi-typescript` run on TypeScript 6.0 (with an npm `overrides` entry) while `oxlint-tsgolint` uses TypeScript 7 internally; rare type-checking disagreements are possible until `openapi-typescript` (or a replacement) supports TypeScript 7.
* **OpenAPI 3.2 readiness:** `openapi-typescript` 7.x reads OpenAPI 3.1.0 cleanly but ignores OpenAPI 3.2 `itemSchema` for SSE streams, so SSE event payloads are typed via explicit named `components.schemas` entries.

### Revisit triggers

* Upgrade to TypeScript 7 and remove the `overrides` entry once `openapi-typescript` (or a replacement) supports TypeScript 7 natively.
* Replace `openapi-typescript` (for example with `Kubb` or a maintained successor) if it stalls when TypeScript 7 or OpenAPI 3.2 `itemSchema` support is needed.
* Add runtime response validation if `webapp/` is ever deployed independently from `crates/fabrica-telemetry-api` at different commit versions.
* Consider `oxfmt` in place of Prettier 3 once `oxfmt` reaches 1.0 stability.

## Follow-up decisions

This ADR unblocks and reconciles the concrete implementation stories tracked for the Observability Web UI and telemetry packaging:

1. **Scaffold `webapp/` foundation, OpenAPI 3.1 emission, embedded UI serving, and CI/check gates (foundation milestone for `#67`):**
   * Add deterministic OpenAPI 3.1.0 emission (`crates/fabrica-telemetry-api/openapi.json`) via `utoipa` covering all [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md) `/v1/*` routes and SSE component schemas, plus a freshness test in `crates/fabrica-telemetry-api/tests/`.
   * Embed `webapp/dist/` in `crates/fabrica-telemetry-api` via `rust-embed` (default `embed-ui` feature) with `--no-ui` / `FABRICA_TELEMETRY_UI_ENABLED=false` opt-out, immutable `/assets/*` caching, `no-cache` SPA fallback preserving percent-encoded `[bot]` paths and `/v1/*` JSON 404s, and [ADR 0008](./0008-observability-web-ui-and-dashboard.md)'s CSP/security headers.
   * Scaffold `webapp/` (React 19, TypeScript 6.0, Vite 8 with `127.0.0.1:5180` loopback `/v1` proxy, `openapi-typescript` + `openapi-fetch`, Oxlint + `oxlint-tsgolint`, Prettier 3, Vitest 5 + React Testing Library, `.npmrc`, `webapp/AGENTS.md`, `webapp/README.md`), pin Node.js 26 LTS and `forwardPorts` (`5180`, `8080`) in `.devcontainer/devcontainer.json`, and wire `./tools/check` (`--skip-webapp`) and `.github/workflows/ci.yml`.
2. **Implement Observability Web UI shell, live SSE/polling client, Live Agent Fleet, and Agent Activity views (`#67`):**
   * Build the global application shell (`react-router`, CSS Modules + light/dark `tokens.css`, repository/agent/time-window selectors, `/v1/health` sync & staleness banner), `webapp/src/api/stream.ts` SSE/polling controller, `webapp/src/lib/githubLinks.ts`, View 1 (`/`), and View 2 (`/agents` and `/agents/{agent}` with `encodeURIComponent` `[bot]` links) with colocated Vitest component and security tests.
3. **Implement Engineering System KPIs, Issue Trace Drill-Down, and Backlog/CONWIP views (`#68`):**
   * Build View 3 (`/kpis`), View 4 (`/issues` and `/issues/{n}`), and View 5 (`/backlog`) with pure declarative React SVG visualizations (7-bucket stacked phase-wait bar with orthogonal `rework_ms`, horizontal Gantt phase-span timeline, and rolling command/CI baseline sparklines) strictly compliant with `style-src 'self'` and verified by Vitest tests.
4. **Integrate `webapp/dist/` packaging into container and release pipelines (`#66`):**
   * Add the pinned Node.js frontend build stage to `deploy/Dockerfile.telemetry` (copying `webapp/dist/` into the Rust builder while keeping the runtime stage Node-free) and add the `build-webapp` artifact job to `.github/workflows/release.yml` feeding both `build-binaries` and `publish-oci`.
5. **Add browser end-to-end and automated accessibility verification (follow-up after `#67` and `#68`):**
   * Introduce a Playwright + `@axe-core/playwright` suite exercising the embedded UI served by `fabrica-telemetry-api`, asserting zero CSP `securitypolicyviolation` events, real-browser SSE reconnection/polling degradation, percent-encoded `[bot]` deep links, and WCAG 2.1 AA compliance.
