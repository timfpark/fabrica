---
title: "ADR 0008: Observability Web UI, Live Agent Fleet View, and Dashboard Deployment"
description: Defines the embedded build-free Rust-served observability web UI, four read-only operator dashboard views, SSE live-update and degradation behavior, security and reverse-proxy auth posture, and container and Docker Compose packaging
author: Tim Park
ms.date: 2026-12-11
ms.topic: concept
subsystems:
  - observability
  - deploy
  - repo
keywords:
  - adr
  - observability
  - web-ui
  - dashboard
  - fleet
  - sse
  - security
  - deployment
estimated_reading_time: 12
---

## Decision summary

* Status: Accepted (2026-12-11); amends [ADR 0005](./0005-outer-runner-runtime-packaging-and-adoption.md) (adds `crates/fabrica-telemetry-ui`, `ghcr.io/<owner>/fabrica-telemetry-api` container packaging, and extends `.devcontainer/`/CI Node.js LTS scope to zero-dependency `node --check` JS syntax validation) and [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md) (clarifies `--allow-insecure-no-auth` on loopback-published private networks so `FABRICA_TELEMETRY_INGEST_TOKEN` remains enforced on `/v1/ingest/*` when set, and adds `fabrica-telemetry-api healthcheck` for exec-form container health checks)
* Subsystems: `observability`, `deploy`, `repo`
* Fabrica serves a **purpose-built, strictly read-only Observability Web UI** directly from `crates/fabrica-telemetry-api` via a new **Implementation** crate **`crates/fabrica-telemetry-ui`**, using **embedded, build-free ES2022 modules, semantic HTML, modern CSS, and inline SVG charts**—introducing zero `package.json`, `node_modules`, frontend bundler, or `.devcontainer/` toolchain changes.
* The MVP dashboard delivers **four operator views** consuming [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md)'s Phase 1 `/v1/*` read-only JSON endpoints and `GET /v1/stream/events` SSE stream:
  1. **Live Agent Fleet & Active Work (`/`):** per-agent liveness (`active`, `idle`, `stale`, `offline`, `unmonitored`), current Stage 1–7, active issue/PR, model, client-side live elapsed timer, host profile, recent errors, and collapsible live event tail.
  2. **Engineering System KPIs & Baselines (`/kpis`):** merge throughput, Lead/Cycle Time distributions (`p50`/`p90`/`p95`) with 7-bucket wall-clock phase breakdowns and orthogonal `rework_ms`, review effectiveness by `(author_model, reviewer_model)`, rolling pre/post-merge command and CI baselines, lock health, escalations, and AI spend per merged PR.
  3. **Life-of-an-Issue Trace Drill-Down (`/issues` and `/issues/{n}`):** paginated issue index and chronological `issue_trace_id` timeline joining multi-agent runner stages, retries, CI checks, human pauses, and reconciled GitHub merge/close milestones.
  4. **Backlog & CONWIP Visibility (`/backlog`):** read-only active CONWIP utilization, in-flight work items, backlog lock contention, and `backlog.row_malformed` / `backlog.prerequisite_anomaly` diagnostics.
* Live updates use **Server-Sent Events (`GET /v1/stream/events`)** with `Last-Event-ID` replay, `stream.resync_required` snapshot recovery, 45s keep-alive watchdog, and automatic graceful degradation to bounded REST polling when streaming is blocked by a proxy.
* Security defaults enforce **loopback-only host exposure (`127.0.0.1:8080`)**, strictly read-only routes with zero write credentials, **reverse-proxy authentication + server-side `FABRICA_TELEMETRY_READ_TOKEN` injection** for shared deployments (never query-string tokens or `localStorage`), a **strict Content Security Policy (`default-src 'none'`)**, and **DOM-safe rendering (`textContent` / `createElement` / `createElementNS`, forbidding `innerHTML`)** against untrusted GitHub payloads.
* Packaging ships the UI inside the single static `fabrica-telemetry-api` binary and a minimal `ghcr.io/<owner>/fabrica-telemetry-api` multi-arch OCI image, wired into `deploy/compose.example.yml` behind an opt-in `profiles: ["observability"]` profile so stateless pools remain unchanged by default.

## Context

[ADR 0003](./0003-stage-prompts-contracts-observability.md) defines 15 canonical `fabrica.*` metrics and an ingestion-ready NDJSON event catalog (`telemetry_schema_version: 1`, `event_id`, deterministic `issue_trace_id`). [ADR 0005](./0005-outer-runner-runtime-packaging-and-adoption.md) establishes a Rust-first Cargo workspace (retaining Node.js only for `markdownlint-cli2`) and 1:1 container-per-identity agent pools. [ADR 0006](./0006-github-app-agent-identities.md) adds Spanish A–Z GitHub App agent identities (`<slug>[bot]`), and [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md) defines the Phase 1 Rust telemetry database (`crates/fabrica-telemetry-sqlite`, `crates/fabrica-telemetry-postgres`), live agent heartbeat and liveness model, read-only GitHub timeline reconciler, `/v1/*` analytical query API, and `GET /v1/stream/events` SSE stream.

Operators running multi-agent pools need a web dashboard to observe live fleet activity (issues, stages, PRs, peer reviews, CI, stalled agents) and track engineering-system performance (throughput, lead/cycle time phase breakdowns, review effectiveness, build/CI duration trends, escalations, and AI credit/token spend) without tailing individual container NDJSON logs.

Before implementing the web UI, Fabrica must settle five architectural choices without compromising [ADR 0005](./0005-outer-runner-runtime-packaging-and-adoption.md)'s lean Rust-only workspace, single-binary ergonomics, or strict security boundaries against untrusted GitHub issue and PR content:

1. Web UI architecture, stack, and hosting model.
2. Core MVP dashboard views and read-only contracts against [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md)'s Phase 1 API.
3. Live update transport, reconnection, and graceful degradation behavior.
4. Security, authentication, network exposure, and XSS defense posture.
5. Build, CI validation, container/release packaging, and local Docker Compose wiring.

## Decisions

### 1. Web UI architecture, stack, and hosting model

#### Embedded, build-free SPA served directly by `crates/fabrica-telemetry-api`

Fabrica embeds the Observability Web UI directly into `crates/fabrica-telemetry-api` through a dedicated Rust **Implementation** library crate, **`crates/fabrica-telemetry-ui`**, serving static assets at `/` and `/assets/*` on the same HTTP origin as `/v1/*`:

* **Crate boundary (preserving [ADR 0005](./0005-outer-runner-runtime-packaging-and-adoption.md) crate-kind rules):**
  * `crates/fabrica-telemetry-ui` (**Implementation**, lib): depends only on `crates/fabrica-core` (plus HTTP/embedding crates such as `axum` and `http`), **never** on sibling Implementation crates (`crates/fabrica-telemetry`, `crates/fabrica-telemetry-sqlite`, `crates/fabrica-telemetry-postgres`, or `crates/fabrica-github`). It embeds static assets from `crates/fabrica-telemetry-ui/assets/` at compile time (`include_bytes!` / `include_str!` or `rust-embed`), exposes an `axum::Router` serving `/`, SPA fallback routes (`/kpis`, `/issues`, `/issues/{n}`, `/backlog`), and `/assets/*` with security and cache headers.
  * `crates/fabrica-telemetry-api` (**Binary**, bin): composes the `crates/fabrica-telemetry` `/v1/*` router and the `crates/fabrica-telemetry-ui` router onto the same listener. UI serving is enabled by default and toggleable via `--no-ui` or `FABRICA_TELEMETRY_UI_ENABLED=false` for headless API-only deployments.
* **Zero-build-step frontend stack:**
  * Static assets consist of semantic HTML (`index.html`), modern CSS (`app.css` with custom properties, CSS Grid/Flexbox, responsive layout, and automatic light/dark `prefers-color-scheme` support), native **ES2022 modules** (`app.js`, `api.js`, `sse.js`, `charts.js`, `views/fleet.js`, `views/kpis.js`, `views/issues.js`, `views/backlog.js`), and **inline SVG** visualizations (stacked phase-wait bars, percentile bars, duration sparklines, CONWIP gauges).
  * **Zero Node.js build pipeline:** No `package.json`, `package-lock.json`, `node_modules`, TypeScript transpiler, or bundler (Vite/Webpack/esbuild) is added to the repository, `.devcontainer/`, `deploy/Dockerfile`, or `.github/workflows/release.yml`. Cross-compiling `fabrica-telemetry-api` for all four static targets (`linux-x86_64`, `linux-aarch64`, `darwin-arm64`, `darwin-x86_64`) remains pure `cargo build --release --locked`.
  * **Same-origin API consumption:** Because the UI and `/v1/*` endpoints share one origin, the UI requires zero CORS configuration, cannot drift out of sync with the API version, and exercises the exact same versioned JSON contracts used by CLI tools and external integrations.
  * **Cache busting:** Asset URLs embed the crate's compile-time build/version hash (or `ETag` derived from asset content hashes) with `Cache-Control: public, max-age=31536000, immutable` on fingerprinted assets and `Cache-Control: no-cache` on `index.html`.

### 2. Core dashboard views and operator workflows

All MVP views are **strictly read-only** and consume [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md)'s Phase 1 `/v1/*` endpoints.

#### Global application shell

* Persistent header with:
  * **Repository selector** (`?repo=<owner/name>`), populated from active repositories observed in `/v1/fleet/agents` and `/v1/health`.
  * **Time-window selector** (`24h`, `7d`, `30d`, or custom `from`/`to` RFC 3339 bounds) applied consistently to analytical endpoints.
  * **Navigation tabs** for the four views (`/`, `/kpis`, `/issues`, `/backlog`), using History API client-side routing with deep-linkable URLs (so `/issues/42?repo=timfpark/fabrica` loads directly on refresh).
  * **Live stream & sync status badge** displaying SSE state (`Live`, `Reconnecting`, `Polling`, `Offline`) plus backend type and last GitHub reconciler sync timestamp from `GET /v1/health`.

#### View 1: Live Agent Fleet & Active Work (`/` — default view)

* **Data sources:** `GET /v1/fleet/agents` hydrated on load, updated incrementally by `fleet.updated` and `telemetry.event` SSE frames.
* **Operator display:**
  * Fleet status summary strip showing counts for `active`, `idle`, `stale`, `offline`, and `unmonitored` agents.
  * Per-agent cards/table rows displaying: agent identity (`<slug>[bot]`), accessible status indicator (color + label + icon), current stage (Stages 1–7, `Idle`, or `Draining`), active issue `#N` (in-app link to `/issues/{n}`), active PR `#P` (external GitHub link), active Copilot model, client-side live ticking elapsed stage duration computed from `stage_started_at`, `active_issue_count`, host profile (`os`/`arch`/containerized), `last_seen_at`, and truncated/redacted `last_error` or recent escalation callout.
  * Collapsible **Live Event Tail** (bounded to the latest 100 events in memory, filterable by agent, stage, or level) so operators can monitor stage transitions and check outcomes in real time without running `docker logs`.

#### View 2: Engineering System KPIs & Baselines (`/kpis`)

* **Data sources:** `GET /v1/kpis/summary`, `GET /v1/reviews/effectiveness`, `GET /v1/locks/health`, `GET /v1/baselines/commands`, and `GET /v1/baselines/ci`.
* **Operator display:**
  * **Throughput & Lead/Cycle Time:** `merged_prs` (highlighting `human_merged_prs` reconciled from Stage 6 handoffs), Lead Time and Cycle Time percentiles (`p50`, `p90`, `p95`, `mean`), and an inline SVG **7-bucket stacked phase-wait bar** (`pre_claim_triage_wait_ms`, `pre_claim_backlog_wait_ms`, `active_agent_execution_ms` with `copilot_llm_ms`/`local_checks_ms` sub-attribution, `remote_ci_wait_ms`, `peer_review_queue_wait_ms`, `human_wait_ms`, `unattributed_gap_ms`) paired with an orthogonal `rework_ms` callout so rework is never double-counted.
  * **Review Effectiveness & Cross-Model Calibration:** Table grouped by `(author_model, reviewer_model)` showing findings count, disposition rates (`fixed`, `disputed`, `deferred`), first-pass approval rate, rework rounds, and `review_queue_wait_ms` p50/p90.
  * **Rolling Command & CI Baselines:** Pre-merge (`branch_context=pr`) vs. post-merge (`branch_context=main`) p50/p90 duration comparison tables and SVG trend sparklines grouped by `(command_fingerprint, cache_state, host_profile)` and `(check_name, runner_label)`.
  * **Escalations, Lock Health & AI Spend:** Escalation counts by reason, Backlog lock contention rate / `lock_wait_ms` & `lock_hold_ms` p50-p90 / stale-lock deletions / conflict retries, and AI cost metrics (`total_ai_credits`, `credits_per_merge`, `tokens_per_merge`).

#### View 3: Life-of-an-Issue Trace Drill-Down (`/issues` and `/issues/{n}`)

* **Data sources:** `GET /v1/issues` (cursor-paginated list, filterable by lifecycle status such as `active`, `awaiting_human_merge`, `merged`, `closed`, `escalated`, or owner agent) and `GET /v1/issues/{issue_number}/timeline` (plus live `lifecycle.updated` SSE refreshes when viewing an active issue).
* **Operator display:**
  * **Issue header:** Issue `#N`, deterministic `issue_trace_id`, lifecycle status, owner agent, linked PR `#P`, Lead/Cycle Time totals, rework rounds, AI credits/tokens, and sanitized external links to GitHub.
  * **Phase-span SVG timeline:** Horizontal wall-clock Gantt/phase bar visualizing each phase bucket, human pauses (`needs-triage`, `needs-clarification`, `needs-human`, `pr.handoff_human_merge`), and multi-agent handoffs between author and peer reviewer.
  * **Chronological unified event trace:** Unified feed of runner events (Stages 1–7, local check commands, CI runs, retry attempts, escalations) and reconciled GitHub milestones (`issue.created`, label transitions, `pr.merged_reconciled`, `issue.completed_reconciled`) showing timestamp, actor/agent, stage, model, duration, and credits.

#### View 4: Backlog & CONWIP Visibility (`/backlog`)

* **Data sources:** Read-only composition of `GET /v1/kpis/summary` (active CONWIP counts and `backlog.row_malformed` / `backlog.prerequisite_anomaly` totals), `GET /v1/fleet/agents` (per-agent `active_issue_count`), `GET /v1/locks/health`, and `GET /v1/issues` (active, `awaiting_human_merge`, and queued/escalated items).
* **Operator display:**
  * Active CONWIP utilization summary and per-agent active slot breakdown.
  * In-flight and human-handoff issue queue table with elapsed wait time and owner.
  * Backlog integrity & lock health panel surfacing `backlog.row_malformed` and `backlog.prerequisite_anomaly` signals alongside lock contention metrics, directing operators to GitHub Issues and `./tools/backlog-lock` for manual remediation (zero mutation actions in the UI).

### 3. Live update transport, reconnection, and graceful degradation

* **Primary transport — Server-Sent Events (SSE):** The UI connects to `GET /v1/stream/events?repo=<owner/name>&topics=fleet,lifecycle,events` using the browser's native `EventSource` API, matching [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md) without introducing WebSocket upgrade complexity.
* **Hydrate-then-stream pattern:** Switching repositories or navigating to a view executes an authoritative REST fetch first, then applies incremental `fleet.updated`, `lifecycle.updated`, and `telemetry.event` frames to in-memory state.
* **Reconnection & replay:**
  * `EventSource` automatically sends `Last-Event-ID` on transient disconnects to replay missed events up to [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md)'s server replay window (default 1,000 events).
  * On receiving `stream.resync_required` (client fell behind the replay window or server restarted with a gap), the UI triggers a full REST snapshot refresh for the active view while preserving current filters and scroll position.
  * On connection errors where the browser closes the `EventSource`, the client reconnects using bounded exponential backoff with jitter (`1s -> 2s -> 4s -> 8s -> 16s -> 30s` cap).
  * **Keep-alive watchdog:** [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md) emits keep-alive comments or `stream.heartbeat` frames every 15 seconds. If 45 seconds elapse with no frame, the UI transitions its status badge to `Reconnecting`, closes the stale stream, and re-establishes SSE + snapshot sync.
* **Graceful degradation to bounded polling:**
  * After 3 consecutive SSE connection failures (for example, a corporate proxy buffering or blocking `text/event-stream`), the UI automatically switches to bounded REST polling (`15s` on `/` and active `/issues/{n}`, `60s` on `/kpis` and `/backlog`), displays a visible `Polling (SSE unavailable)` badge, and retries SSE periodically (every 5 minutes) or on manual operator click.
  * **Background tab throttling:** When `document.visibilityState === "hidden"`, client-side 1-second elapsed timers and periodic KPI polls pause; on tab focus, elapsed timers resume and a lightweight refresh runs if the tab was hidden for more than 60 seconds.
  * **Lag & restart transparency:** When `GET /v1/health` shows delayed GitHub timeline reconciliation or an agent transitions to `stale`/`offline`, the UI renders an explicit staleness banner rather than presenting frozen numbers as current.

### 4. Security, authentication, and network exposure posture

#### Strictly read-only MVP surface

* `crates/fabrica-telemetry-ui` exposes only `GET` and `HEAD` static asset routes. No UI route triggers GitHub writes, backlog edits, or agent control actions.
* Phase 1 `fabrica-telemetry-api` holds at most the shared read-only GitHub App credential (for timeline reconciliation) and never stores write-capable agent tokens. All telemetry payloads are already redacted by `SecretRedactor` in `fabrica-observability` and scrubbed defensively at ingestion ([ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md)).

#### Network binding and authentication

| Deployment topology               | Bind & exposure                                                                                                         | Authentication model                                                                                                                                                                                                                                                            |
|-----------------------------------|-------------------------------------------------------------------------------------------------------------------------|---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| Local host binary                 | `127.0.0.1:8080` (default)                                                                                              | Loopback-only direct browser access; no auth header required locally.                                                                                                                                                                                                           |
| Local Docker Compose pool         | `0.0.0.0:8080` inside container; published **only** on host `127.0.0.1:8080:8080` + private `fabrica_telemetry` network | Passes `--allow-insecure-no-auth` (with `FABRICA_TELEMETRY_READ_TOKEN` unset) so local browser/`EventSource` reads need no header while `FABRICA_TELEMETRY_INGEST_TOKEN` still guards `/v1/ingest/*` when set; allowed **only** with loopback host publish and private network. |
| Shared team / tailnet / corporate | Internal container network behind TLS reverse proxy (Caddy / Nginx); never expose unauthenticated `0.0.0.0` externally  | Reverse proxy enforces user identity (OIDC / SSO / Tailscale / Cloudflare Access), injects `Authorization: Bearer ${FABRICA_TELEMETRY_READ_TOKEN}` on `/v1/*` and `/v1/stream/events` (with proxy buffering disabled), and blocks external access to `/v1/ingest/*`.            |

* **Clarification to [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md) (`--allow-insecure-no-auth`):** When `fabrica-telemetry-api` binds `0.0.0.0` inside an isolated container network with `--allow-insecure-no-auth` and `FABRICA_TELEMETRY_READ_TOKEN` unset, read-only UI, `/v1/*` query, and `/v1/stream/events` routes allow unauthenticated access while `/v1/ingest/*` still requires `Authorization: Bearer ${FABRICA_TELEMETRY_INGEST_TOKEN}` whenever `FABRICA_TELEMETRY_INGEST_TOKEN` is set (preventing `FABRICA_TELEMETRY_READ_TOKEN` from implicitly falling back to `FABRICA_TELEMETRY_INGEST_TOKEN` in this mode). Without `--allow-insecure-no-auth`, non-loopback binds still refuse to start unless authentication is configured per [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md).
* **No query-string tokens or `localStorage` secrets:** Because browser `EventSource` cannot set custom `Authorization` headers, shared deployments **must** inject `FABRICA_TELEMETRY_READ_TOKEN` server-side at the reverse proxy (or authenticate via an OIDC/cookie proxy in front of `fabrica-telemetry-api`). Passing `FABRICA_TELEMETRY_READ_TOKEN` in URL query parameters is forbidden (prevents leakage into browser history, `Referer` headers, and access logs), and the UI never stores bearer tokens in `localStorage` or `sessionStorage`.
* **Ingress isolation:** Reverse proxies exposing the dashboard to human operators must deny external routing to `/v1/ingest/*`; agent containers reach `/v1/ingest/*` exclusively over the private container/cluster network using `FABRICA_TELEMETRY_INGEST_TOKEN`.

#### XSS and untrusted-data defense

GitHub issue titles, PR titles, labels, actor logins, and `last_error` messages are untrusted external inputs:

* **Strict HTTP security headers** attached to every response from `crates/fabrica-telemetry-ui`:
  * `Content-Security-Policy: default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data:; connect-src 'self'; font-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'`
  * `X-Content-Type-Options: nosniff`
  * `Referrer-Policy: no-referrer`
  * `Permissions-Policy: camera=(), microphone=(), geolocation=()`
* **CSP-compliant styling invariant:** Because `style-src 'self'` blocks `<style>` elements and inline `style` attributes (including `setAttribute("style", ...)` on HTML or SVG nodes), all views and inline SVG chart helpers (`charts.js`) must style elements exclusively through CSS classes in `app.css` and SVG geometry/presentation attributes (`x`, `y`, `width`, `height`, `d`, `fill`, `stroke`, `viewBox`, etc.), never inline `style` attributes or `<style>` blocks.
* **DOM-safe rendering invariant:** Every view renders untrusted JSON fields strictly via `document.createElement`, `document.createElementNS`, and `.textContent` / safe attribute setters. Using `innerHTML`, `outerHTML`, `insertAdjacentHTML`, `document.write`, `eval`, or `new Function` is forbidden and guarded by an automated static test in `crates/fabrica-telemetry-ui`.
* **Safe external link construction:** GitHub links are synthesized strictly from validated `owner/repo` regex matches and integer issue/PR numbers (`https://github.com/<owner>/<repo>/issues/<n>` and `https://github.com/<owner>/<repo>/pull/<p>`) rather than rendering raw URLs from telemetry payloads, always with `target="_blank" rel="noopener noreferrer"`.

### 5. Packaging, Docker Compose wiring, and CI validation

#### Binary and OCI container packaging

* **Static release binaries (`.github/workflows/release.yml`):** Build and publish `fabrica-telemetry-api-<tag>-<platform>.tar.gz` (with `.sha256` checksums, combined `SHA256SUMS.txt`, and build provenance attestations) alongside `fabrica` across `linux-x86_64`, `linux-aarch64`, `darwin-arm64`, and `darwin-x86_64`. Because the UI is embedded in Rust, no extra asset archive is required.
* **Minimal OCI container image (`deploy/Dockerfile.telemetry`):** Add a multi-stage Dockerfile compiling `cargo build --release --locked -p fabrica-telemetry-api` and copying the stripped binary into a minimal `ubuntu:24.04` (or distroless/slim) non-root runtime stage containing only `ca-certificates`, non-root user `fabrica` (UID `10001`), and `/var/lib/fabrica` for SQLite WAL persistence—omitting `git`, `gh`, `copilot`, `curl`, and `wget` to keep the telemetry image small and free of unnecessary tooling. Because minimal/distroless runtime stages include no shell or external HTTP client, `fabrica-telemetry-api` provides a built-in `fabrica-telemetry-api healthcheck` subcommand (probing `http://127.0.0.1:8080/v1/health` via its embedded HTTP client and exiting `0` on HTTP `200`) invoked via exec-form `HEALTHCHECK CMD ["/usr/local/bin/fabrica-telemetry-api", "healthcheck"]`. Publish multi-arch (`linux/amd64`, `linux/arm64`) images as `ghcr.io/<owner>/fabrica-telemetry-api:<semver>` in `.github/workflows/release.yml` with provenance attestations.

#### Local Docker Compose wiring (`deploy/compose.example.yml` and `docs/operations.md`)

* Add an optional `telemetry-api` service under `profiles: ["observability"]` in `deploy/compose.example.yml`:
  * Preserves zero-friction default startup (`docker compose --env-file deploy/.env -f deploy/compose.example.yml up -d` starts only the stateless agent pool).
  * Enables the database + web dashboard with one flag (`docker compose --env-file deploy/.env -f deploy/compose.example.yml --profile observability up -d`).
  * Listens on `0.0.0.0:8080` inside the container, publishes **only** to host loopback (`127.0.0.1:${FABRICA_TELEMETRY_PORT:-8080}:8080`), passes `--allow-insecure-no-auth` (permitting unauthenticated read-only UI/query/SSE access on the loopback-published private network while continuing to enforce `FABRICA_TELEMETRY_INGEST_TOKEN` on `/v1/ingest/*` when set), mounts named volume `telemetry_data:/var/lib/fabrica`, mounts the shared read-only `fabrica_ro_app_key` secret (mode `0400`) for GitHub timeline/human-merge reconciliation, enforces `security_opt: [no-new-privileges:true]` and `cap_drop: [ALL]`, and uses exec-form `HEALTHCHECK` (`["/usr/local/bin/fabrica-telemetry-api", "healthcheck"]`) against `http://127.0.0.1:8080/v1/health`.
  * Shares a private `fabrica_telemetry` bridge network with the agent containers; agent containers pass optional `FABRICA_TELEMETRY_API_URL: ${FABRICA_TELEMETRY_API_URL:-}` and `FABRICA_TELEMETRY_INGEST_TOKEN: ${FABRICA_TELEMETRY_INGEST_TOKEN:-}` so operators can enable shipping via `deploy/.env` without modifying `.fabrica/config.yml`.
* Extend `docs/operations.md` with a concise **Observability dashboard and telemetry API** section covering local Compose profile startup, accessing `http://127.0.0.1:8080`, SQLite backup/retention, and a reference reverse-proxy configuration (Nginx/Caddy) with `proxy_buffering off` for SSE and server-side `FABRICA_TELEMETRY_READ_TOKEN` injection.

#### Validation in `./tools/check` and `.github/workflows/ci.yml`

* **Rust workspace gates (unchanged commands, expanded coverage):** `./tools/check` and `.github/workflows/ci.yml` (`rust-fmt`, `rust-clippy`, `rust-test`) automatically build and test `crates/fabrica-telemetry-ui`, including unit/router tests asserting:
  * All referenced assets exist and serve with expected `Content-Type` and `Cache-Control` headers.
  * SPA routes (`/`, `/kpis`, `/issues`, `/issues/42`, `/backlog`) return `200 OK` with `index.html`, while unknown `/v1/*` routes still return JSON `404`.
  * Strict CSP and security headers are present on every UI response.
  * Static asset guard test fails if any JS asset introduces `innerHTML`, `outerHTML`, `insertAdjacentHTML`, `document.write`, `eval(`, or `new Function(`.
* **Zero-dependency JS syntax check:** Add a lightweight `node --check` step in `./tools/check` over `crates/fabrica-telemetry-ui/assets/**/*.js` (reusing Node.js LTS already present in `.devcontainer/` and `ci.yml`'s `check` job for `markdownlint-cli2`—requiring zero npm packages).

## Alternatives considered

### 1. Embedded TypeScript / React / Vite SPA

A React or Svelte SPA compiled via Vite offers a familiar component ecosystem, but introduces `package.json`, `package-lock.json`, `node_modules`, a Node.js build step in `deploy/Dockerfile` and `.github/workflows/release.yml`, Dependabot/npm supply-chain churn, and slower cross-platform builds—all for a focused four-view read-only operator dashboard. Native ES2022 modules, modern CSS, and inline SVG achieve full interactivity and timeline fidelity with zero build dependencies.

### 2. Server-rendered HTML templates (Askama/Maud) + HTMX

Server-rendered templates with HTMX avoid a frontend bundler, but would couple HTML rendering directly to `crates/fabrica-telemetry` query execution (violating clean Implementation-crate separation unless duplicated through HTTP), still require vendoring HTMX JS, and make live 1-second elapsed-stage timers and interactive SVG phase-decomposition timelines awkward without custom client-side JavaScript anyway. Consuming `/v1/*` JSON directly keeps `crates/fabrica-telemetry-ui` cleanly decoupled and validates the public API contracts continuously.

### 3. Separate frontend application and container

Running a dedicated Nginx/Node frontend container adds a second image to release, CORS/proxy routing complexity in local Docker Compose, and version-skew risk between UI and `/v1/*` API schemas. Embedding the UI in `crates/fabrica-telemetry-api` (with `--no-ui` opt-out) gives single-binary simplicity locally while still allowing organizations to host a custom external UI against `/v1/*` if desired.

### 4. Pre-built Grafana dashboards only (OTel / Prometheus / Loki)

Relying solely on Grafana dashboards requires operators to deploy and maintain multiple extra containers (Grafana, Prometheus/OTel Collector, Loki) even for a 3-agent local pool, and still cannot natively render Fabrica's multi-agent `issue_trace_id` wall-clock phase decomposition or live `agent_fleet_state` without custom plugins. Fabrica continues exporting OTLP metrics (with `agent` labels per [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md)) and `stderr` NDJSON so teams with existing Grafana stacks can pair them with the embedded UI.

## Consequences

* **Zero toolchain bloat:** The repository remains Rust-only for application code; `.devcontainer/devcontainer.json` requires no new tools, and `cargo build --release --locked` continues producing self-contained static binaries.
* **Immediate single-command operator visibility:** Running `fabrica-telemetry-api` locally (or `docker compose --profile observability up -d`) immediately serves both the `/v1/*` API and the live dashboard at `http://127.0.0.1:8080`.
* **Strong default security against untrusted GitHub input:** Strict CSP (requiring CSS classes and SVG presentation attributes instead of inline `style` attributes), DOM-safe rendering (`textContent`), validated GitHub link templates, loopback-only host exposure (including the loopback-published private-network boundary in local Compose), and reverse-proxy token injection for shared deployments eliminate common dashboard XSS and token-leak failure modes.
* **Modest bespoke UI discipline:** Without a frontend framework or TypeScript compiler, contributors must keep ES2022 modules small, modular, and covered by `node --check`, static security-invariant tests in Rust, and clean DOM helper utilities.
* **Future Phase 2 extensibility:** Because the UI is strictly read-only in Phase 1 and cleanly isolated in `crates/fabrica-telemetry-ui`, any future Phase 2 operational views (such as `github_outbox` queue depth or `ledger_work_items` inspection) can be added as incremental read-only views without altering the architecture.

## Follow-up decisions

The following concrete, agent-ready implementation stories execute this ADR once [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md) Phase 1's `crates/fabrica-telemetry-api` and `/v1/*` endpoints are in place:

1. **Scaffold `crates/fabrica-telemetry-ui` and wire into `crates/fabrica-telemetry-api` (`crates/fabrica-telemetry-ui`, `crates/fabrica-telemetry-api`, `tools/check`):**
   * Create **Implementation** crate `crates/fabrica-telemetry-ui` (depending only on `crates/fabrica-core` + HTTP crates) embedding static assets from `crates/fabrica-telemetry-ui/assets/`, serving `/`, SPA fallback routes (`/kpis`, `/issues`, `/issues/{n}`, `/backlog`), and `/assets/*` with content-hashed cache headers and strict CSP / `X-Content-Type-Options` / `Referrer-Policy` / `Permissions-Policy` headers.
   * Mount the UI router in `crates/fabrica-telemetry-api` with `--no-ui` / `FABRICA_TELEMETRY_UI_ENABLED` opt-out while keeping unknown `/v1/*` paths returning JSON `404`; ensure `--allow-insecure-no-auth` permits unauthenticated read-only UI/query/SSE routes without disabling `FABRICA_TELEMETRY_INGEST_TOKEN` validation on `/v1/ingest/*` when set, and add the `fabrica-telemetry-api healthcheck` subcommand probing `http://127.0.0.1:8080/v1/health`.
   * Add Rust unit/integration tests for asset serving, SPA fallback, security headers, and a static guard rejecting `innerHTML`/`outerHTML`/`insertAdjacentHTML`/`document.write`/`eval`/`new Function` in JS assets; add zero-dependency `node --check` validation of `crates/fabrica-telemetry-ui/assets/**/*.js` to `./tools/check`.
2. **Implement UI shell, API/SSE client, and Live Agent Fleet view (`crates/fabrica-telemetry-ui`):**
   * Build the responsive shell (`index.html`, `app.css`, `app.js`, `api.js`, `sse.js`, DOM-safe helpers) with repository selector, time-range selector, client-side routing, `/v1/health` sync indicator, and `EventSource` SSE client supporting `Last-Event-ID`, `stream.resync_required` snapshot recovery, 45s keep-alive watchdog, exponential backoff, automatic fallback to bounded REST polling, and background-tab throttling.
   * Build the **Live Agent Fleet & Active Work (`/`)** view consuming `GET /v1/fleet/agents` and live `fleet.updated` / `telemetry.event` frames with liveness status strip, per-agent cards/table, live client-side elapsed stage timers, sanitized GitHub links, `last_error` indicators, and collapsible live event tail.
3. **Implement Engineering System KPIs, Issue Trace Drill-Down, and Backlog/CONWIP views (`crates/fabrica-telemetry-ui`):**
   * Build reusable inline SVG chart helpers (`charts.js`) for 7-bucket stacked phase-wait bars, percentile distributions, baseline sparklines, and CONWIP gauges styled strictly via CSS classes and SVG geometry/presentation attributes (no inline `style` attributes or `<style>` blocks under `style-src 'self'`).
   * Build **Engineering System KPIs (`/kpis`)** consuming `/v1/kpis/summary`, `/v1/reviews/effectiveness`, `/v1/locks/health`, `/v1/baselines/commands`, and `/v1/baselines/ci`.
   * Build **Life-of-an-Issue Trace Drill-Down (`/issues` and `/issues/{n}`)** consuming `/v1/issues` and `/v1/issues/{n}/timeline` (with live `lifecycle.updated` refreshes for active issues).
   * Build **Backlog & CONWIP Visibility (`/backlog`)** surfacing CONWIP utilization, active/handoff work items, lock contention, and `backlog.row_malformed` / `backlog.prerequisite_anomaly` diagnostics.
4. **Container packaging, release artifacts, Docker Compose profile, and operations docs (`deploy/`, `.github/workflows/release.yml`, `docs/operations.md`):**
   * Add `deploy/Dockerfile.telemetry` (minimal non-root runtime stage with `fabrica-telemetry-api`, `ca-certificates`, `/var/lib/fabrica`, and exec-form `HEALTHCHECK CMD ["/usr/local/bin/fabrica-telemetry-api", "healthcheck"]`) and update `.github/workflows/release.yml` to publish `fabrica-telemetry-api` static archives + checksums + attestations and multi-arch `ghcr.io/<owner>/fabrica-telemetry-api` OCI images.
   * Add the opt-in `telemetry-api` service (`profiles: ["observability"]`, container bind `0.0.0.0:8080` with `--allow-insecure-no-auth` for read-only UI/query/SSE and `FABRICA_TELEMETRY_INGEST_TOKEN` enforced on `/v1/ingest/*`, host loopback publish `127.0.0.1:8080:8080`, `telemetry_data` volume, `fabrica_ro_app_key` secret, internal `fabrica_telemetry` network, and exec-form `healthcheck`) and optional agent `FABRICA_TELEMETRY_API_URL` / `FABRICA_TELEMETRY_INGEST_TOKEN` env wiring to `deploy/compose.example.yml`.
   * Document local dashboard startup (including the loopback-only Compose auth boundary), SQLite persistence, and shared reverse-proxy auth + SSE (`proxy_buffering off`, server-side `FABRICA_TELEMETRY_READ_TOKEN` injection, `/v1/ingest/*` external block) in `docs/operations.md`.
