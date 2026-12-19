---
title: "ADR 0008: Observability Web UI, Live Agent Fleet View, and Dashboard Deployment"
description: Defines the functional scope, five read-only multi-repo and per-agent operator views, SSE live-update and degradation behavior, security and reverse-proxy auth posture, and deployment requirements for Fabrica's observability dashboard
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
estimated_reading_time: 10
---

## Decision summary

* Status: Accepted (2026-12-11); amends [ADR 0005](./0005-outer-runner-runtime-packaging-and-adoption.md) (adds `ghcr.io/<owner>/fabrica-telemetry-api` container packaging) and [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md) (clarifies `--allow-insecure-no-auth` on loopback-published private networks so `FABRICA_TELEMETRY_INGEST_TOKEN` remains enforced on `/v1/ingest/*` when set, and adds `fabrica-telemetry-api healthcheck` for exec-form container health checks); amended 2026-12-13 by [ADR 0017](./0017-workflow-topology-observability-and-longitudinal-progression.md) (expands the dashboard to six top-level views with the Workflow Topology View at `/topology`, upgrades `/issues` into a Longitudinal Issue Execution View, and adds first-pass vs. loop-impact attribution to `/issues/:issueNumber`); amended 2026-12-13 by [ADR 0018](./0018-factory-metrics-view-and-backlog-retirement.md) (retires View 5 `/backlog` into a query-preserving redirect to `/kpis`, renames View 3 `/kpis` to **Factory Metrics** with a three-band layout, removes Backlog Lock Health, parser anomaly counters, Command Baselines, active-work callout, and orthogonal rework callout from the UI, and simplifies Rolling CI Baselines). Webapp implementation decisions (frontend stack, build toolchain, API client generation, asset hosting/embedding, and UI CI validation) were deferred to `#60` and are settled in [ADR 0009](./0009-webapp-implementation-architecture.md).
* Subsystems: `observability`, `deploy`, `repo`
* Fabrica provides a **purpose-built, strictly read-only Observability Web UI** consuming [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md)'s Phase 1 `/v1/*` read-only JSON endpoints and `GET /v1/stream/events` SSE stream, with UI serving toggleable (`--no-ui` / `FABRICA_TELEMETRY_UI_ENABLED=false`) for headless API-only deployments.
* The MVP dashboard delivers **five operator views**, supporting both **per-repository** (`?repo=<owner/name>`) and **All repositories** (`repo` omitted) scopes plus cross-repo **per-agent** slicing:
  1. **Live Agent Fleet & Active Work (`/`):** per-`(repo, agent)` liveness (`active`, `idle`, `stale`, `offline`, `unmonitored`), current Stage 1–7, repository badge (when viewing All repositories), active issue/PR, model, client-side live elapsed timer, host profile, recent errors, and collapsible live event tail.
  2. **Agent Activity & Cross-Repo Drill-Down (`/agents` and `/agents/{agent}`):** fleet-wide roster grouped by unique agent identity across repositories, and per-agent drill-down showing live status across every repository the agent serves, per-repo and aggregate throughput/reviews/AI spend, unified authored and peer-reviewed work history across repositories, and a chronological agent event feed.
  3. **Engineering System KPIs & Baselines (`/kpis`):** merge throughput, Lead/Cycle Time distributions (`p50`/`p90`/`p95`) with 7-bucket wall-clock phase breakdowns and orthogonal `rework_ms`, review effectiveness by `(author_model, reviewer_model)`, rolling pre/post-merge command and CI baselines, lock health, escalations, and AI spend per merged PR (sliceable by repository and/or agent).
  4. **Life-of-an-Issue Trace Drill-Down (`/issues` and `/issues/{n}`):** paginated issue index (across one or all repositories, filterable by status, agent, and author/reviewer role) and chronological `issue_trace_id` timeline joining multi-agent runner stages, retries, CI checks, human pauses, and reconciled GitHub merge/close milestones.
  5. **Backlog & CONWIP Visibility (`/backlog`):** read-only active CONWIP utilization (per repository when viewing All repositories), in-flight work items, backlog lock contention, and `backlog.row_malformed` / `backlog.prerequisite_anomaly` diagnostics.
* Live updates use **Server-Sent Events (`GET /v1/stream/events`)** with `Last-Event-ID` replay, `stream.resync_required` snapshot recovery, 45s keep-alive watchdog, and automatic graceful degradation to bounded REST polling when streaming is blocked by a proxy.
* Security defaults enforce **loopback-only host exposure (`127.0.0.1:8080`)**, strictly read-only routes with zero write credentials, **reverse-proxy authentication + server-side `FABRICA_TELEMETRY_READ_TOKEN` injection** for shared deployments (never query-string tokens or `localStorage`), a **strict Content Security Policy (`default-src 'none'`)**, and **XSS-safe rendering** against untrusted GitHub payloads.
* Deployment ships `fabrica-telemetry-api` as static release binaries and a minimal `ghcr.io/<owner>/fabrica-telemetry-api` multi-arch OCI image, wired into `deploy/compose.example.yml` behind an opt-in `profiles: ["observability"]` profile so stateless pools remain unchanged by default.

## Context

[ADR 0003](./0003-stage-prompts-contracts-observability.md) defines 15 canonical `fabrica.*` metrics and an ingestion-ready NDJSON event catalog (`telemetry_schema_version: 1`, `event_id`, deterministic `issue_trace_id`). [ADR 0005](./0005-outer-runner-runtime-packaging-and-adoption.md) establishes a Rust-first Cargo workspace and 1:1 container-per-identity agent pools. [ADR 0006](./0006-github-app-agent-identities.md) adds Spanish A–Z GitHub App agent identities (`<slug>[bot]`), and [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md) defines the Phase 1 Rust telemetry database (`crates/fabrica-telemetry-sqlite`, `crates/fabrica-telemetry-postgres`), live agent heartbeat and liveness model, read-only GitHub timeline reconciler, `/v1/*` analytical query API, and `GET /v1/stream/events` SSE stream.

Operators running multi-agent pools need a web dashboard to observe live fleet activity (issues, stages, PRs, peer reviews, CI, stalled agents) and track engineering-system performance (throughput, lead/cycle time phase breakdowns, review effectiveness, build/CI duration trends, escalations, and AI credit/token spend) without tailing individual container NDJSON logs.

Because this dashboard is expected to evolve over time alongside the broader web ecosystem, this ADR intentionally separates **what** the Observability Web UI must do from **how** the web application is implemented. Specifically, this ADR settles:

1. Purpose-built dashboard scope and strictly read-only API consumption against [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md).
2. Core MVP dashboard views and operator workflows.
3. Live update transport, reconnection, and graceful degradation behavior.
4. Security, authentication, network exposure, and XSS defense requirements.
5. Telemetry service container packaging and local Docker Compose deployment boundaries.

Decisions about **how** the web application itself is architected, built, typed, tested, and served (frontend language/framework, build tooling, OpenAPI/client generation, asset embedding vs. separate hosting, and UI CI checks) are deferred to a dedicated follow-up ADR tracked in `#60`.

## Decisions

### 1. Purpose-built read-only dashboard scope

Fabrica delivers a **purpose-built, strictly read-only Observability Web UI** dedicated to Fabrica's live fleet state, multi-agent `issue_trace_id` timelines, and engineering-system KPIs rather than relying solely on external Grafana dashboards:

* **API-contract driven:** The web UI consumes [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md)'s versioned `/v1/*` read-only JSON endpoints and `GET /v1/stream/events` SSE stream—the same public contracts available to CLI tools and external integrations.
* **Headless opt-out:** Operators who run `fabrica-telemetry-api` purely as a JSON/SSE backend (for example, behind custom internal dashboards) can disable UI serving via `--no-ui` or `FABRICA_TELEMETRY_UI_ENABLED=false`.
* **Deferred implementation architecture (`#60`):** Frontend framework/stack selection, workspace layout, build pipeline, API client generation, static asset embedding/serving, and UI test/lint tooling are intentionally left undecided here and will be settled in `#60` before UI implementation begins.

### 2. Core dashboard views and operator workflows

All MVP views are **strictly read-only** and consume [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md)'s Phase 1 `/v1/*` endpoints.

#### Global application shell

* Persistent header with:
  * **Repository selector** (`All repositories` when `repo` is omitted, or a single `?repo=<owner/name>`), populated from active repositories observed in `/v1/fleet/agents` and `/v1/health`. Selecting `All repositories` aggregates fleet, agent, KPI, issue, and backlog views across every ingested repository; selecting a single repository scopes every view to that application repository.
  * **Optional agent filter** (`All agents` or `?agent=<actor>`) on views that support per-agent slicing (`/`, `/kpis`, `/issues`), complemented by direct click-through from any displayed agent login to `/agents/{agent}`.
  * **Time-window selector** (`24h`, `7d`, `30d`, or custom `from`/`to` RFC 3339 bounds) applied consistently to analytical endpoints.
  * **Navigation tabs** for the five views (`/`, `/agents`, `/kpis`, `/issues`, `/backlog`), with deep-linkable URLs (for example `/issues/42?repo=timfpark/fabrica` or `/agents/octo-agent-alejandro%5Bbot%5D`, percent-encoding `[bot]` logins in path segments) and responsive light/dark presentation (`prefers-color-scheme`).
  * **Live stream & sync status badge** displaying SSE state (`Live`, `Reconnecting`, `Polling`, `Offline`) plus backend type and last GitHub reconciler sync timestamp from `GET /v1/health`.

#### View 1: Live Agent Fleet & Active Work (`/` — default view)

* **Data sources:** `GET /v1/fleet/agents` (with optional `repo` and `agent` query parameters) hydrated on load, updated incrementally by `fleet.updated` and `telemetry.event` SSE frames.
* **Operator display:**
  * Fleet status summary strip showing counts for `active`, `idle`, `stale`, `offline`, and `unmonitored` agents.
  * Per-`(repo, agent)` cards/table rows displaying: agent identity (`<slug>[bot]`, in-app link to `/agents/{agent}`), repository badge (visible in `All repositories` mode, click-to-scope), accessible status indicator (color + label + icon), current stage (Stages 1–7, `Idle`, or `Draining`), active issue `#N` (in-app link to `/issues/{n}?repo=<owner/name>`), active PR `#P` (external GitHub link), active Copilot model, client-side live ticking elapsed stage duration computed from `stage_started_at`, `active_issue_count`, host profile (`os`/`arch`/containerized), `last_seen_at`, and truncated/redacted `last_error` or recent escalation callout.
  * Collapsible **Live Event Tail** (bounded to the latest 100 events in memory, displaying repository badges in `All repositories` mode and filterable by repository, agent, stage, or level) so operators can monitor stage transitions and check outcomes in real time without running `docker logs`.

#### View 2: Agent Activity & Cross-Repo Drill-Down (`/agents` and `/agents/{agent}`)

* **Data sources:** `GET /v1/agents` (index view, respecting optional `?repo=` and time window) and `GET /v1/agents/{agent}/activity` (detail view, percent-encoded `{agent}`, respecting optional `?repo=` and time window, plus live `fleet.updated` / `telemetry.event` SSE frames filtered by `agent`).
* **Operator display:**
  * **Agent roster (`/agents`):** table grouped by unique agent identity across all repositories (or scoped to the selected repository), displaying rolled-up liveness status (`active > stale > idle > unmonitored > offline`), active repositories served, live `active_issue_count`, authored issues, merged PRs, Stage 4 peer reviews submitted, escalations, total AI credits, and `last_seen_at`.
  * **Agent drill-down (`/agents/{agent}`):**
    * **Live status across repositories:** one status strip/card per `(repo, agent)` runner instance showing current stage, active issue/PR, model, and client-side live elapsed timer so an agent operating across multiple application repositories is visible at a glance.
    * **Per-repository and aggregate metrics:** summary cards and per-repo breakdown table showing authored issues, merged PRs, Stage 4 peer reviews submitted, escalations, active execution time, and AI credits/tokens across the selected time window.
    * **Unified cross-repo work history:** table of issues and PRs where the agent participated across repositories, tagged with repository badge and participation role (`author`, `reviewer`, or `both`), linking directly to `/issues/{n}?repo=<owner/name>` and sanitized external GitHub URLs.
    * **Chronological agent event feed:** cursor-paginated feed of recent runner events emitted by that agent across repositories (narrowable to a single repository via the header selector).

#### View 3: Engineering System KPIs & Baselines (`/kpis`)

* **Data sources:** `GET /v1/kpis/summary`, `GET /v1/reviews/effectiveness`, `GET /v1/locks/health`, `GET /v1/baselines/commands`, and `GET /v1/baselines/ci` (each accepting optional `repo`—aggregating across all repositories when omitted—and optional `agent` where applicable).
* **Operator display:**
  * **Throughput & Lead/Cycle Time:** `merged_prs` (highlighting `human_merged_prs` reconciled from Stage 6 handoffs), Lead Time and Cycle Time percentiles (`p50`, `p90`, `p95`, `mean`), and a **7-bucket stacked phase-wait visualization** (`pre_claim_triage_wait_ms`, `pre_claim_backlog_wait_ms`, `active_agent_execution_ms` with `copilot_llm_ms`/`local_checks_ms` sub-attribution, `remote_ci_wait_ms`, `peer_review_queue_wait_ms`, `human_wait_ms`, `unattributed_gap_ms`) paired with an orthogonal `rework_ms` callout so rework is never double-counted.
  * **Review Effectiveness & Cross-Model Calibration:** Table grouped by `(author_model, reviewer_model)` showing findings count, disposition rates (`fixed`, `disputed`, `deferred`), first-pass approval rate, rework rounds, and `review_queue_wait_ms` p50/p90.
  * **Rolling Command & CI Baselines:** Pre-merge (`branch_context=pr`) vs. post-merge (`branch_context=main`) p50/p90 duration comparison tables and trend sparklines grouped by `(command_fingerprint, cache_state, host_profile)` and `(check_name, runner_label)`.
  * **Escalations, Lock Health & AI Spend:** Escalation counts by reason, Backlog lock contention rate / `lock_wait_ms` & `lock_hold_ms` p50-p90 / stale-lock deletions / conflict retries, and AI cost metrics (`total_ai_credits`, `credits_per_merge`, `tokens_per_merge`).

#### View 4: Life-of-an-Issue Trace Drill-Down (`/issues` and `/issues/{n}`)

* **Data sources:** `GET /v1/issues` (cursor-paginated list across one or all repositories, filterable by lifecycle status such as `active`, `awaiting_human_merge`, `merged`, `closed`, `escalated`, plus `agent` and `role=any|author|reviewer`) and `GET /v1/issues/{issue_number}/timeline?repo=<owner/name>` (plus live `lifecycle.updated` SSE refreshes when viewing an active issue).
* **Operator display:**
  * **Issue index (`/issues`):** displays a `repo` column when viewing `All repositories`, with clickable owner/agent identities (`/agents/{agent}`) and deep links to `/issues/{n}?repo=<owner/name>`.
  * **Issue header (`/issues/{n}?repo=<owner/name>`):** Repository, Issue `#N`, deterministic `issue_trace_id`, lifecycle status, owner agent (link to `/agents/{agent}`), linked PR `#P`, Lead/Cycle Time totals, rework rounds, AI credits/tokens, and sanitized external links to GitHub.
  * **Phase-span timeline:** Horizontal wall-clock Gantt/phase visualization showing each phase bucket, human pauses (`needs-triage`, `needs-clarification`, `needs-human`, `pr.handoff_human_merge`), and multi-agent handoffs between author and peer reviewer.
  * **Chronological unified event trace:** Unified feed of runner events (Stages 1–7, local check commands, CI runs, retry attempts, escalations) and reconciled GitHub milestones (`issue.created`, label transitions, `pr.merged_reconciled`, `issue.completed_reconciled`) showing timestamp, actor/agent, stage, model, duration, and credits.

#### View 5: Backlog & CONWIP Visibility (`/backlog`)

* **Data sources:** Read-only composition of `GET /v1/kpis/summary` (active CONWIP counts and `backlog.row_malformed` / `backlog.prerequisite_anomaly` totals), `GET /v1/fleet/agents` (per-`(repo, agent)` `active_issue_count`), `GET /v1/locks/health`, and `GET /v1/issues` (active, `awaiting_human_merge`, and queued/escalated items).
* **Operator display:**
  * Active CONWIP utilization summary (grouped per repository when `All repositories` is selected, since `limits.max_active_backlog_items` and `refs/fabrica/locks/backlog` are per-repository) and per-agent active slot breakdown.
  * In-flight and human-handoff issue queue table with repository badge (in `All repositories` mode), elapsed wait time, and owner (link to `/agents/{agent}`).
  * Backlog integrity & lock health panel surfacing `backlog.row_malformed` and `backlog.prerequisite_anomaly` signals alongside lock contention metrics, directing operators to GitHub Issues and `fabrica backlog lock` for manual remediation (zero mutation actions in the UI).

### 3. Live update transport, reconnection, and graceful degradation

* **Primary transport — Server-Sent Events (SSE):** The UI connects to `GET /v1/stream/events?topics=fleet,lifecycle,events[&repo=<owner/name>][&agent=<actor>]`, matching [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md) without introducing WebSocket upgrade complexity. Omitting `repo` subscribes across all repositories; navigating to `/agents/{agent}` or applying an agent filter passes `agent=<actor>` to narrow live frames.
* **Hydrate-then-stream pattern:** Switching repositories or navigating to a view executes an authoritative REST fetch first, then applies incremental `fleet.updated`, `lifecycle.updated`, and `telemetry.event` frames to in-memory state.
* **Reconnection & replay:**
  * Reconnects send `Last-Event-ID` on transient disconnects to replay missed events up to [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md)'s server replay window (default 1,000 events).
  * On receiving `stream.resync_required` (client fell behind the replay window or server restarted with a gap), the UI triggers a full REST snapshot refresh for the active view while preserving current filters and scroll position.
  * On connection errors where the stream closes, the client reconnects using bounded exponential backoff with jitter (`1s -> 2s -> 4s -> 8s -> 16s -> 30s` cap).
  * **Keep-alive watchdog:** [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md) emits keep-alive comments or `stream.heartbeat` frames every 15 seconds. If 45 seconds elapse with no frame, the UI transitions its status badge to `Reconnecting`, closes the stale stream, and re-establishes SSE + snapshot sync.
* **Graceful degradation to bounded polling:**
  * After 3 consecutive SSE connection failures (for example, a corporate proxy buffering or blocking `text/event-stream`), the UI automatically switches to bounded REST polling (`15s` on `/`, `/agents/{agent}`, and active `/issues/{n}`, `60s` on `/agents`, `/kpis`, and `/backlog`), displays a visible `Polling (SSE unavailable)` badge, and retries SSE periodically (every 5 minutes) or on manual operator click.
  * **Background tab throttling:** When the browser tab is hidden, client-side 1-second elapsed timers and periodic KPI polls pause; on tab focus, elapsed timers resume and a lightweight refresh runs if the tab was hidden for more than 60 seconds.
  * **Lag & restart transparency:** When `GET /v1/health` shows delayed GitHub timeline reconciliation or an agent transitions to `stale`/`offline`, the UI renders an explicit staleness banner rather than presenting frozen numbers as current.

### 4. Security, authentication, and network exposure posture

#### Strictly read-only MVP surface

* The web UI exposes only read-only (`GET` and `HEAD`) document/asset routes. No UI route triggers GitHub writes, backlog edits, or agent control actions.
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

GitHub issue titles, PR titles, labels, actor logins, and `last_error` messages are untrusted external inputs. Regardless of the frontend implementation chosen in `#60`, the dashboard must enforce these security invariants:

* **Strict HTTP security headers** attached to every UI response:
  * `Content-Security-Policy: default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data:; connect-src 'self'; font-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'`
  * `X-Content-Type-Options: nosniff`
  * `Referrer-Policy: no-referrer`
  * `Permissions-Policy: camera=(), microphone=(), geolocation=()`
* **No inline scripts, inline styles, or raw HTML injection:** Untrusted telemetry and GitHub strings must always be rendered as text—never injected as raw HTML or evaluated dynamically—and styling/charting must operate without inline `<script>`, `<style>`, or `style="..."` attributes under `style-src 'self'`.
* **Safe external link construction:** GitHub links are synthesized strictly from validated `owner/repo` regex matches and integer issue/PR numbers (`https://github.com/<owner>/<repo>/issues/<n>` and `https://github.com/<owner>/<repo>/pull/<p>`) rather than rendering raw URLs from telemetry payloads, always with `target="_blank" rel="noopener noreferrer"`.

### 5. Telemetry service packaging and local Docker Compose wiring

#### Binary and OCI container packaging

* **Static release binaries (`.github/workflows/release.yml`):** Build and publish `fabrica-telemetry-api-<tag>-<platform>.tar.gz` (with `.sha256` checksums, combined `SHA256SUMS.txt`, and build provenance attestations) alongside `fabrica` across `linux-x86_64`, `linux-aarch64`, `darwin-arm64`, and `darwin-x86_64`.
* **Minimal OCI container image (`deploy/Dockerfile.telemetry`):** Add a multi-stage Dockerfile compiling `cargo build --release --locked -p fabrica-telemetry-api` and copying the stripped binary into a minimal `ubuntu:24.04` (or distroless/slim) non-root runtime stage containing only `ca-certificates`, non-root user `fabrica` (UID `10001`), and `/var/lib/fabrica` for SQLite WAL persistence—omitting `git`, `gh`, `copilot`, `curl`, and `wget` to keep the telemetry image small and free of unnecessary tooling. Because minimal/distroless runtime stages include no shell or external HTTP client, `fabrica-telemetry-api` provides a built-in `fabrica-telemetry-api healthcheck` subcommand (probing `http://127.0.0.1:8080/v1/health` via its embedded HTTP client and exiting `0` on HTTP `200`) invoked via exec-form `HEALTHCHECK CMD ["/usr/local/bin/fabrica-telemetry-api", "healthcheck"]`. Publish multi-arch (`linux/amd64`, `linux/arm64`) images as `ghcr.io/<owner>/fabrica-telemetry-api:<semver>` in `.github/workflows/release.yml` with provenance attestations.
* **Webapp build, asset packaging, and CI validation (deferred to `#60`):** How web UI assets are compiled, bundled or hosted alongside `fabrica-telemetry-api`, and validated in `./tools/check`, `.github/workflows/ci.yml`, `deploy/Dockerfile.telemetry`, and `.github/workflows/release.yml` will be defined by the webapp implementation ADR (`#60`).

#### Local Docker Compose wiring (`deploy/compose.example.yml` and `docs/operations.md`)

* Add an optional `telemetry-api` service under `profiles: ["observability"]` in `deploy/compose.example.yml`:
  * Preserves zero-friction default startup (`docker compose --env-file deploy/.env -f deploy/compose.example.yml up -d` starts only the stateless agent pool).
  * Enables the database + web dashboard with one flag (`docker compose --env-file deploy/.env -f deploy/compose.example.yml --profile observability up -d`).
  * Listens on `0.0.0.0:8080` inside the container, publishes **only** to host loopback (`127.0.0.1:${FABRICA_TELEMETRY_PORT:-8080}:8080`), passes `--allow-insecure-no-auth` (permitting unauthenticated read-only UI/query/SSE access on the loopback-published private network while continuing to enforce `FABRICA_TELEMETRY_INGEST_TOKEN` on `/v1/ingest/*` when set), mounts named volume `telemetry_data:/var/lib/fabrica`, mounts the shared read-only `fabrica_ro_app_key` secret (mode `0400`) for GitHub timeline/human-merge reconciliation, enforces `security_opt: [no-new-privileges:true]` and `cap_drop: [ALL]`, and uses exec-form `HEALTHCHECK` (`["/usr/local/bin/fabrica-telemetry-api", "healthcheck"]`) against `http://127.0.0.1:8080/v1/health`.
  * Shares a private `fabrica_telemetry` bridge network with the agent containers; agent containers pass optional `FABRICA_TELEMETRY_API_URL: ${FABRICA_TELEMETRY_API_URL:-}` and `FABRICA_TELEMETRY_INGEST_TOKEN: ${FABRICA_TELEMETRY_INGEST_TOKEN:-}` so operators can enable shipping via `deploy/.env` without modifying `.fabrica/config.yml`.
* Extend `docs/operations.md` with a concise **Observability dashboard and telemetry API** section covering local Compose profile startup, accessing `http://127.0.0.1:8080`, SQLite backup/retention, and a reference reverse-proxy configuration (Nginx/Caddy) with `proxy_buffering off` for SSE and server-side `FABRICA_TELEMETRY_READ_TOKEN` injection.

## Alternatives considered

### 1. Pre-built Grafana dashboards only (OTel / Prometheus / Loki)

Relying solely on Grafana dashboards requires operators to deploy and maintain multiple extra containers (Grafana, Prometheus/OTel Collector, Loki) even for a 3-agent local pool, and still cannot natively render Fabrica's multi-agent `issue_trace_id` wall-clock phase decomposition or live `agent_fleet_state` without custom plugins. Fabrica continues exporting OTLP metrics (with `agent` labels per [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md)) and `stderr` NDJSON so teams with existing Grafana stacks can pair them with the purpose-built UI.

### 2. Frontend implementation architectures (deferred to `#60`)

Specific frontend implementation models—such as a dedicated typed SPA project (TypeScript + React/Preact/Svelte + Vite with generated OpenAPI clients), a build-free native ES2022 + inline SVG SPA, server-rendered HTML/HTMX, or a separate frontend container—have meaningful long-term trade-offs for evolvability, autonomous agent verification, and workspace tooling. Rather than locking in a frontend stack prematurely here, those options are evaluated in `#60`.

## Consequences

* **Clear product, security, and operational contract:** Operators and contributors have a settled specification for the five read-only views (with both single-repo and all-repo/per-agent slicing), SSE/polling behavior, CSP/XSS invariants, loopback/reverse-proxy auth posture, and Docker Compose observability profile.
* **Decoupled frontend evolution:** Separating *what* the dashboard does (this ADR) from *how* the web application is built (`#60`) lets Fabrica evaluate typed frontend toolchains, API client generation, and UI testing frameworks deliberately for a web app expected to evolve over time.
* **Strong default security against untrusted GitHub input:** Strict CSP (`default-src 'none'`, `style-src 'self'`), text-only rendering of untrusted fields, validated GitHub link templates, loopback-only host exposure, and reverse-proxy token injection for shared deployments eliminate common dashboard XSS and token-leak failure modes regardless of frontend stack.
* **Sequenced UI delivery:** Web UI scaffolding and view implementation wait on `#60` so the frontend project layout, API typing, and CI checks are settled once before code is written; telemetry API packaging and Compose wiring can proceed independently and integrate the web UI once `#60` is accepted.
* **Future Phase 2 extensibility:** Because the MVP UI is strictly read-only and cleanly decoupled behind `/v1/*`, future Phase 2 operational views (such as `github_outbox` queue depth or `ledger_work_items` inspection) can be added incrementally without altering the core API or security boundaries.

## Follow-up decisions

The following concrete stories execute this ADR once [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md) Phase 1's `crates/fabrica-telemetry-api` and `/v1/*` endpoints are in place:

1. **Settle webapp implementation architecture ADR (`#60`):**
   * Evaluate and decide the frontend stack, workspace layout, build pipeline, OpenAPI/client typing strategy, asset hosting/embedding (`--no-ui` opt-out, SPA fallback, security/cache headers), and UI linting/type-checking/testing gates in `./tools/check` and CI.
2. **Implement UI shell, live-update SSE/polling client, Live Agent Fleet, and Agent Activity views (depends on `#60`):**
   * Build the responsive shell with repository selector (`All repositories` or single `<owner>/<name>`), optional agent filter, time-range selector, deep-linkable routing, `/v1/health` sync indicator, and SSE client supporting `Last-Event-ID`, `stream.resync_required` snapshot recovery, 45s keep-alive watchdog, exponential backoff, automatic fallback to bounded REST polling, and background-tab throttling.
   * Build the **Live Agent Fleet & Active Work (`/`)** view consuming `GET /v1/fleet/agents` and live `fleet.updated` / `telemetry.event` frames with liveness status strip, per-`(repo, agent)` cards/table, repository badges, live client-side elapsed stage timers, sanitized GitHub links, `last_error` indicators, and collapsible live event tail.
   * Build the **Agent Activity & Cross-Repo Drill-Down (`/agents` and `/agents/{agent}`)** views consuming `GET /v1/agents` and `GET /v1/agents/{agent}/activity` (with percent-encoded `[bot]` slugs and live `agent`-filtered SSE updates) so operators can slice work, peer reviews, KPIs, and event history by agent across all repositories or a single selected repository.
3. **Implement Engineering System KPIs, Issue Trace Drill-Down, and Backlog/CONWIP views (depends on `#60`):**
   * Build **Engineering System KPIs (`/kpis`)** consuming `/v1/kpis/summary`, `/v1/reviews/effectiveness`, `/v1/locks/health`, `/v1/baselines/commands`, and `/v1/baselines/ci`, including 7-bucket stacked phase-wait visualizations (with orthogonal `rework_ms`), review calibration tables, and baseline duration sparklines.
   * Build **Life-of-an-Issue Trace Drill-Down (`/issues` and `/issues/{n}`)** consuming `/v1/issues` and `/v1/issues/{n}/timeline` (with live `lifecycle.updated` refreshes for active issues), including a horizontal phase-span Gantt visualization and unified event feed.
   * Build **Backlog & CONWIP Visibility (`/backlog`)** surfacing CONWIP utilization, active/handoff work items, lock contention, and `backlog.row_malformed` / `backlog.prerequisite_anomaly` diagnostics.
4. **Telemetry service packaging, Docker Compose profile, and operations docs (`deploy/`, `.github/workflows/release.yml`, `docs/operations.md`):**
   * Ensure `crates/fabrica-telemetry-api` supports `--no-ui` / `FABRICA_TELEMETRY_UI_ENABLED`, preserves `FABRICA_TELEMETRY_INGEST_TOKEN` validation on `/v1/ingest/*` when `--allow-insecure-no-auth` is set for loopback-published private networks, and provides the `fabrica-telemetry-api healthcheck` subcommand probing `http://127.0.0.1:8080/v1/health`.
   * Add `deploy/Dockerfile.telemetry` (minimal non-root runtime stage with `fabrica-telemetry-api`, `ca-certificates`, `/var/lib/fabrica`, and exec-form `HEALTHCHECK CMD ["/usr/local/bin/fabrica-telemetry-api", "healthcheck"]`) and update `.github/workflows/release.yml` to publish `fabrica-telemetry-api` static archives + checksums + attestations and multi-arch `ghcr.io/<owner>/fabrica-telemetry-api` OCI images (incorporating the web UI packaging pipeline once `#60` is accepted).
   * Add the opt-in `telemetry-api` service (`profiles: ["observability"]`, container bind `0.0.0.0:8080` with `--allow-insecure-no-auth` for read-only UI/query/SSE and `FABRICA_TELEMETRY_INGEST_TOKEN` enforced on `/v1/ingest/*`, host loopback publish `127.0.0.1:8080:8080`, `telemetry_data` volume, `fabrica_ro_app_key` secret, internal `fabrica_telemetry` network, and exec-form `healthcheck`) and optional agent `FABRICA_TELEMETRY_API_URL` / `FABRICA_TELEMETRY_INGEST_TOKEN` env wiring to `deploy/compose.example.yml`.
   * Document local dashboard startup (including the loopback-only Compose auth boundary), SQLite persistence, and shared reverse-proxy auth + SSE (`proxy_buffering off`, server-side `FABRICA_TELEMETRY_READ_TOKEN` injection, `/v1/ingest/*` external block) in `docs/operations.md`.
