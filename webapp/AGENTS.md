---
title: Webapp Agent Guide
description: Required validation, security, state isolation and accessibility rules for the Fabrica dashboard
author: Tim Park
ms.date: 2026-12-19
ms.topic: reference
---

## Workspace overview

The **strictly read-only** Observability Web UI is a React 19, TypeScript 6 and Vite 8 SPA. `fabrica-telemetry-api` embeds `webapp/dist/`; production needs neither Node.js nor SSR. Follow [ADR 0008](../docs/adrs/0008-observability-web-ui-and-dashboard.md) for security and live updates and [ADR 0009](../docs/adrs/0009-webapp-implementation-architecture.md) for architecture and tooling.

| Directory         | Contents                                                                                                                                        |
| ----------------- | ----------------------------------------------------------------------------------------------------------------------------------------------- |
| `src/pages/`      | Fleet, Agents, Factory Metrics (`/kpis`) and Issues                                                                                             |
| `src/charts/`     | `PhaseWaitStackedBar`, `PhaseGanttTimeline`, `TrendSparkline`, `ScorecardTrend`, `ThroughputBarChart`, `ConwipCapacityBar` and geometry helpers |
| `src/components/` | Reusable UI primitives                                                                                                                          |
| `src/lib/`        | Shared formatting, routes, filters and hooks                                                                                                    |

* [App.tsx](./src/App.tsx) defines the routes under `ShellProvider` and `AppShell`. `/backlog` is **only a redirect** to `/kpis` that replaces the history entry and preserves valid global filters ([ADR 0018](../docs/adrs/0018-factory-metrics-view-and-backlog-retirement.md)).
* Use [the typed client](./src/api/client.ts) (`openapi-fetch`) for same-origin REST calls and [the SSE controller](./src/api/stream.ts) for streaming. Do not hand-edit `src/api/generated/schema.d.ts`; regenerate from [openapi.json](../crates/fabrica-telemetry-api/openapi.json) with `npm run api:generate` after contract changes.
* See the [webapp README](./README.md) for prerequisites, the loopback `/v1` development proxy and scripts.

## Validation commands

Follow the root [execution mode](../AGENTS.md#execution-mode). The validation and browser commands below are for interactive development and managed implementation or repair, not read-only stages. Before committing, run the full `./tools/check` at the repository root. It includes these gates, which you can also run from `webapp/`:

```bash
npm ci
npm run api:check
npm run format:check
npm run lint
npm run typecheck
npm run test
npm run build
```

* Respect the Node pin in `package.json`. Keep `.npmrc` settings `save-exact=true`, `engine-strict=true` and `ignore-scripts=true`. Document any required dependency build step here and invoke it explicitly; never enable install scripts globally.
* Do not commit internal `registry=` overrides. Use user or system npm config for proxies. Keep `package-lock.json` resolved URLs on `https://registry.npmjs.org/` and preserve optional Linux `x64` native binaries when updating from macOS. Both platforms must support `npm ci`.
* Oxlint runs `--type-aware --deny-warnings`; `tsc --noEmit` remains the authority for strict TypeScript checks. Prettier excludes Markdown; repository Markdown lint and YAML frontmatter rules still apply.
* Use Vitest with jsdom and Testing Library for unit and component tests. Shared matchers live in [the test setup](./src/test/setup.ts).

### Unit & component test assertions (Vitest / Testing Library)

* Avoid `toHaveTextContent("7")` on a composite `<td>` or card. It matches substrings of concatenated descendant text, so `"70.0%"` alone passes even if the count is missing. Likewise, `"0"` matches `"10"` or `"0.0%"`.
* Assert primary and secondary elements independently in `TwoLineCell`, `DispositionCell`, `DistributionCell` and KPI cards. Use exact text queries scoped with `within`, or target each element by `data-testid` and match its text with an anchored regex.
* For example, [KpisPage.test.tsx](./src/pages/kpis/KpisPage.test.tsx) checks the same disposition cell with both `within(cell).getByText("70.0%")` and `within(cell).getByText("7")`.

## Browser E2E tests (Playwright)

`./tools/check` runs Vitest, **not** Playwright. Follow the [browser setup and troubleshooting instructions](./README.md#browser-e2e-tests-playwright) to run `e2e/*.spec.ts` against the rebuilt embedded UI and seeded SQLite fixture. Include WCAG 2.1 AA checks in both light and dark modes (`npm run test:e2e:a11y`).

If macOS Seatbelt blocks Chromium under `copilot --sandbox` (`MachPortRendezvousServer` permission denied), do **not** report `implementation_blocked` for that alone. Keep the Playwright or `@axe-core/playwright` specs, run `./tools/check`, and report the browser limitation. Interactive contributors publish normally; managed implementation or repair stages commit locally and leave publishing to the outer runner. Use the [CI](../.github/workflows/ci.yml) `webapp-e2e` job for browser verification and its `playwright-e2e-artifacts` on failure for Stage 5b `ci_fix`.

## Security and CSP invariants

Preserve the production Content Security Policy (`default-src 'none'; script-src 'self'; style-src 'self'`). Never relax the policy to accommodate a component or library.

* **No inline styles.** Use colocated CSS Modules (`*.module.css`) and semantic custom properties from [tokens.css](./src/styles/tokens.css). No CSS-in-JS, `<style>` tags, JSX `style` props or inline style attributes, including in SVG.
* **Untrusted data is text.** Render GitHub and telemetry fields (including titles, labels, logins and errors) as JSX text nodes. Never use `dangerouslySetInnerHTML`, `innerHTML`, `eval` or `new Function`.
* **Validate external links.** Use [ExternalGitHubLink](./src/components/ExternalGitHubLink.tsx) or `buildGitHubRepoUrl`, `buildGitHubIssueUrl` and `buildGitHubPullRequestUrl` in [githubLinks.ts](./src/lib/githubLinks.ts). Never put raw telemetry URLs or hand-built GitHub strings in `href`. Do not link invalid targets.
* **Preserve scope and encode path segments.** Use `buildAgentPath`, `buildIssuePath`, `buildIssuesStatusPath` and `buildTabHref` from [routes.ts](./src/lib/routes.ts), not hand-built paths or queries. Encode agent path segments with `encodeURIComponent(agent)` for API requests as well as routes (`buildAgentPath` does this) so `[bot]` suffixes round-trip.
* **No client-side secrets.** Never store tokens in `localStorage` or `sessionStorage`, put credentials in query strings, or introduce write credentials.

## UI primitives and visual consistency

* Read URL-synchronized filters, time bounds, fleet telemetry and SSE refresh hooks through `useShell()` in [ShellContext.tsx](./src/shell/ShellContext.tsx). Do not reparse `URLSearchParams` in views or duplicate health and fleet fetches. Recompute rolling preset bounds on refresh, polling and SSE reconnect.
* Import `Panel`, `KeyValueList`, `DataTable`, `StatusPill`, `RepoBadge`, `StateNotice` and `ExternalGitHubLink` from [the component index](./src/components/index.ts). Reuse them for layout, tables, status and empty/error states.
* Preserve obsidian-slate dark and cool-neutral light themes via `prefers-color-scheme`. Use `1px` borders (`--color-border`, `--color-border-subtle`) and tabular figures in numeric and monospaced columns (`dataTableClasses.numeric`, `dataTableClasses.mono` or `font-variant-numeric: tabular-nums`).

### Accessibility (WCAG 2.1 AA) invariants

* Never put `aria-label` on a generic `<div>` or `<span>`. Prefer a native semantic element or use an appropriate role that permits an accessible name.
* **Label in Name (2.5.3):** Include the visible label verbatim in the control's accessible name. Keep both in sync when the label changes, for example from "Show details" to "Hide details".
* Maintain at least `4.5:1` contrast for normal text against every `--color-surface*` and `--color-accent-subtle` background it appears on in both light and dark modes.

## Route and filter-scoped async state

Never display one scope's data under another scope, even while the next request is pending.

1. Key a **single state object** by active route and filters. Keep entity or list data, `nextCursor`, `notFound` and `errorMessage` together. Scope live tails too. See [IssuesPage](./src/pages/issues/IssuesPage.tsx) and [AgentDetailPage](./src/pages/agents/AgentDetailPage.tsx).
2. Guard async writes with a monotonic request sequence counter and a mount flag. Ignore late successes and errors from superseded requests.
3. Clear payloads and pagination cursors immediately on **any scope change or HTTP `404`**, including a same-scope `404`. For network and non-`404` HTTP errors, retain prior data only on a same-scope refresh (`prev !== null && prev.key === targetKey`).
4. For every route- or filter-scoped page, start Vitest regressions with a successful load. Test **cross-scope** navigation to a scope returning `404` or another HTTP/network error. Separately test a **same-scope** background refresh returning HTTP `404`. Assert that old data and cursors disappear in both cases. See [IssuesPage tests](./src/pages/issues/IssuesPage.test.tsx).

## SSE-triggered REST refresh invariants

* **Scope the stream to the broadest live panel on the route.** Use `resolveEffectiveStreamAgent` in [ShellContext.tsx](./src/shell/ShellContext.tsx). For example, `/kpis` omits `agent` from `/v1/stream/events` so repository-wide Band 1 receives other agents' updates, while analytical requests still honor the toolbar `?agent=` filter.
* **Bound the trailing debounce.** The shell pauses REST polling while SSE is healthy. Start a `maxWait` timer on the first `fleet.updated` or `lifecycle.updated` frame in a burst. Reset only the trailing timer on subsequent frames so sustained traffic cannot postpone refresh indefinitely.
* **Coalesce same-scope live refreshes.** Reuse [useCoalescedRefresh](./src/lib/useCoalescedRefresh.ts). While a request is in flight, queue just one follow-up instead of advancing the request sequence. Publish the current result before starting the follow-up. On scope change or unmount, invalidate the sequence and clear timers and pending work.
* **Require Vitest fake-timer regressions.** Verify that sustained bursts trigger refresh by `maxWait` and that the hook publishes a slow response (`latency > maxWait`) before starting exactly one queued follow-up. See [useCoalescedRefresh tests](./src/lib/useCoalescedRefresh.test.ts).

## SVG visualization rules

* **Geometry only:** Inside `<svg>` use only geometric primitives (rectangles, lines, paths, polygons) and native `<title>`. No SVG `<text>` or inline styles. Use CSS Module classes and tokens for fills, strokes and focus rings.
* **Semantic HTML:** Put legends, axes, docked hover/focus inspectors and companion accessible data tables in HTML styled with CSS Modules, not floating SVG tooltips. Provide keyboard equivalents for pointer interactions.
* **Preferred interaction:** Keep `<svg role="img" aria-label="...">` non-focusable. Never put `tabIndex` or controls inside it: descendants are presentational to assistive technology. Pair pointer hover/click with companion HTML buttons for focus, navigation and pinning, and an `aria-live="polite"` HTML inspector. See `PhaseWaitStackedBar` and `TrendSparkline`.
* **Direct SVG focus:** If shapes must receive focus, use `<svg role="group" aria-label="...">` instead. Give each interactive shape `role="button"`, `tabIndex={0}`, `aria-label`, `aria-pressed` and Enter/Space handlers. See `PhaseGanttTimeline` and [ThroughputBarChart](./src/charts/ThroughputBarChart.tsx).
* **Stable inspectors:** Place variable-height docked `aria-live="polite"` inspectors after **all** hover, focus and click triggers (SVG marks, legends, toggles and interactive companion rows) in both DOM order and CSS visual flow. Never reorder an inspector above a trigger: expansion can move the trigger out from under the pointer and repeatedly toggle hover. See [PhaseWaitStackedBar](./src/charts/PhaseWaitStackedBar.tsx) and [PhaseGanttTimeline](./src/charts/PhaseGanttTimeline.tsx).
* **Regression tests:** For every new or modified expandable inspector, assert DOM order in Vitest. In Playwright, compare the pointer target's `boundingBox()` coordinates before and after hover expands the inspector. Never mask movement with forced clicks or arbitrary sleeps.
* **Timeline hit targets:** Project span, marker and cycle hit targets independently. Give even sub-second and zero-duration records a visible, clickable and keyboard-focusable width. Keep targets non-overlapping within each track. Expand hit areas, not recorded start times, end times or durations. See the [compressed retry](./src/charts/PhaseGanttTimeline.test.tsx#L243-L296) and [zero-duration span and compression](./src/charts/PhaseGanttTimeline.test.tsx#L317-L365) geometry tests.
* **Pure math:** Start with small TypeScript geometry helpers. For complex scales, domains or ticks, pure `d3-scale` or `d3-time` math is allowed. Never introduce DOM-mutating or inline-style frameworks such as Chart.js, ECharts, Recharts or `d3-selection`.
