---
title: "ADR 0018: Retire /backlog View and Reimagine /kpis as Factory Metrics"
description: Retires the /backlog dashboard tab, reimagines /kpis as a three-band Factory Metrics view, and specifies CONWIP cap telemetry, server-side time-bucketed throughput, additive Rework phase-wait breakdowns, and multi-status issue filtering
author: Tim Park
ms.date: 2026-12-16
ms.topic: concept
subsystems:
  - observability
  - agent
  - repo
keywords:
  - adr
  - observability
  - factory-metrics
  - kpis
  - backlog
  - conwip
  - throughput
  - rework
  - telemetry
  - webapp
estimated_reading_time: 14
---

## Decision summary

* Status: Accepted (2026-12-13); amends [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md) (adds optional `max_active_backlog_items` to `runner.heartbeat` and `agent_fleet_state`, forward-only migrations `0003_conwip_cap.sql`, `0004_phase_rework_subtotals.sql`, and `0005_issue_lifecycle_recency_indexes.sql` in SQLite and PostgreSQL, repository-scoped `conwip_capacity` rollup on `GET /v1/kpis/summary`, additive first-pass and rework sub-attribution fields on `PhaseBreakdownSummary`, server-side bucketed throughput endpoint `GET /v1/kpis/throughput`, and comma-separated multi-status filtering on `GET /v1/issues`), [ADR 0008](./0008-observability-web-ui-and-dashboard.md) (retires View 5 `/backlog` into a query-preserving client-side redirect to `/kpis`, renames View 3 `/kpis` to **Factory Metrics** with a three-band layout, removes Backlog Lock Health, parser anomaly counters, Rolling Command Baselines, active-work callout, and orthogonal rework callout from the Web UI, and simplifies Rolling CI Baselines), and [ADR 0017](./0017-workflow-topology-observability-and-longitudinal-progression.md) (updates top-level `NAV_TABS` from six tabs back to five focused views: `Fleet | Agents | Topology | Factory Metrics | Issues`); amended 2026-12-18 by [ADR 0032](./0032-delivery-efficiency-analytics.md) (add a delivery scorecard and ranked bottlenecks alongside operational KPIs).
* Subsystems: `observability`, `agent`, `repo`
* **Retire `/backlog` and rename `/kpis` to Factory Metrics:** Remove `Backlog` from top-level navigation (`Fleet (/) | Agents (/agents) | Topology (/topology) | Factory Metrics (/kpis) | Issues (/issues)`), retain `/kpis` as the canonical URL (avoiding reverse-proxy collisions with Prometheus `/metrics` endpoints and preserving existing bookmarks), and keep `/backlog` as a client-side redirect (`<Navigate replace />`) to `/kpis` preserving valid global query parameters (`repo`, `agent`, `window`, `from`, `to`). This frees `/backlog` for a potential Phase 2 (`ledger.mode: api`) true upcoming prioritized Backlog view backed by `ledger_work_items`.
* **Three-band "State of the Factory Floor" layout on `/kpis`:**
  1. **Band 1 — Live Floor Capacity (`Live · right now` badge):** Repository-scoped per-repository and aggregate CONWIP utilization gauges (`active_conwip / max_active_backlog_items`, degrading gracefully when caps are unreported) rendered as strict-CSP geometric-SVG bars segmented into **In Flight** (`in_progress` + `awaiting_review`), **Held by Human Merge** (`awaiting_human_merge`), and **Free capacity**, with **Escalated** displayed adjacent to (outside) the CONWIP bar so non-consumption of CONWIP slots is immediately clear. Direct click-through links navigate to `/issues?status=...` instead of duplicating an in-flight queue table.
  2. **Band 2 — Throughput & Delivery Flow (windowed):** Adjustable time-unit throughput (`Hour` | `Day` | `Week`, persisted in `?bucket=`) with headline delivery rate (`PRs / <unit>`, split autonomous vs. human-merged) and a strict-CSP geometric-SVG bucketed stacked bar chart, Lead/Cycle Time percentiles (`count`, `mean`, `p50`, `p90`, `p95`), and an **Option A 8-bucket additive Phase-Wait Breakdown** breaking out `Rework` directly alongside first-pass Execution, CI Wait, and Review Queue (summing cleanly to 100% of Lead Time with zero double-counting) while removing both the orthogonal rework callout and the active/escalated in-flight callout.
  3. **Band 3 — Quality, Cost & CI Health (windowed):** Retains **Escalations & AI Spend**, **Review Effectiveness & Cross-Model Calibration**, and a simplified **Rolling CI Baselines** table (hiding `Post-merge main` and `p50 delta` columns unless `branch_context == "main"` samples exist, while preserving non-`"pr"` / non-`"main"` contexts cleanly). Removes **Backlog Lock Health**, **Backlog parser anomaly counters**, and **Rolling Command Baselines** from the Web UI while keeping their backend endpoints (`GET /v1/locks/health`, `GET /v1/baselines/commands`, and `KpisSummaryResponse` anomaly counts) intact for CLI/ops or a future Operations view.
* **Minimal additive backend telemetry (ADR 0007 amendment):** Report optional `limits.max_active_backlog_items` on `runner.heartbeat` and `agent_fleet_state` with deterministic liveness-aware per-repo rollup (surfacing `cap_conflict` on mid-rollout drift and guarding aggregate denominators against missing repo caps); add indexed server-side UTC-bucketed throughput at `GET /v1/kpis/throughput` (zero-filled, capped at `366` buckets with `400 Bad Request` on overflow, exact window-duration rates); add backwards-compatible first-pass and rework sub-attribution fields to `PhaseBreakdownSummary` aligned strictly with [ADR 0017](./0017-workflow-topology-observability-and-longitudinal-progression.md)'s `SpanPassKind::BackwardLoop` (excluding `intra_phase_loop` `local_check_retry` and `human_wait` from `Rework`); and extend `GET /v1/issues?status=` to accept comma-separated `IssueLifecycleStatus` values.
* **Backlog follow-up disposition:** Supersedes `#215` (`BacklogPage` retired), absorbs `#201` (scope-keyed state across all Factory Metrics panels per [ADR 0009](./0009-webapp-implementation-architecture.md)), and narrows `#205` to `CiBaselinesPanel` (superseding the `CommandBaselinesPanel` portion and folding non-`"pr"` / non-`"main"` `branch_context` rendering into the simplified CI Baselines panel).

## Context

In production operation, the Observability Web UI's `/backlog` ("Backlog & CONWIP") and `/kpis` ("Engineering KPIs & Baselines") views ([ADR 0008](./0008-observability-web-ui-and-dashboard.md)) fragment a single operator question—*"what is the state of the factory floor right now, how fast is work shipping, and where is flow constrained?"*—across two overlapping tabs while introducing low-signal noise:

1. **`/backlog` does not show upcoming backlog work:** Phase 1 telemetry has no central ledger (`ledger.mode: github`), so `/backlog` cannot display ready or prerequisite-blocked backlog rows. It only renders already-claimed issues (`in_progress`, `awaiting_review`, `awaiting_human_merge`, `escalated`), duplicating `/issues` and `/agents` while occupying a top-level navigation slot that [ADR 0017](./0017-workflow-topology-observability-and-longitudinal-progression.md) expands to six tabs.
2. **CONWIP utilization lacks its configured cap and clean reconciliation:** `limits.max_active_backlog_items` is not reported in Phase 1 runner heartbeats or telemetry DTOs, leaving operators with raw counts and no denominator. Four overlapping top-row counters on `/backlog` (`Active CONWIP`, `Active Agent Slots`, `In-Flight Issues`, `Human Handoff`) do not visually reconcile into a single capacity bar, nor do they clarify that `Escalated` issues do not consume CONWIP slots.
3. **Live state and windowed metrics are silently conflated:** `active_conwip` and in-flight work sit alongside 24h/7d/30d analytical metrics without an explicit live-vs-windowed boundary, and the identical **Backlog Lock Health** panel is rendered on both `/backlog` and `/kpis` despite `refs/fabrica/locks/backlog` contention being low-level coordination plumbing.
4. **Multiple `/kpis` sections obscure signal behind visual clutter:**
   * *"Rework time (orthogonal to stacked bar)"* hides rework in a jargon-heavy callout below the table instead of surfacing rework directly as an additive segment in the primary stacked bar.
   * *"Active & escalated in-flight work (excluded from merged breakdown)"* duplicates in-flight floor status once a dedicated live CONWIP capacity band sits at the top of the page.
   * **Backlog Lock Health** and **Backlog parser anomaly counters** (`backlog.row_malformed`, `backlog.prerequisite_anomaly`) distract from factory flow and quality metrics.
   * **Rolling Command Baselines** displays opaque one-way hashes (`cmd:<16-hex>`) across dozens of single-sample Copilot shell invocations with sparse sparklines.
   * **Rolling CI Baselines** is valuable for tracking GitHub Actions check durations, but displays permanently empty `Post-merge main` and `p50 delta` columns because the runner currently only emits `branch_context: "pr"`.
5. **No time-unit throughput rate or pace chart:** Operators see only a scalar `merged_prs` total for the entire selected window and cannot inspect delivery pace per adjustable time unit (`Hour` / `Day` / `Week`) to tell whether throughput is accelerating, steady, or stalled.

This ADR amends [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md), [ADR 0008](./0008-observability-web-ui-and-dashboard.md), and [ADR 0017](./0017-workflow-topology-observability-and-longitudinal-progression.md) to retire `/backlog`, reimagine `/kpis` as **Factory Metrics**, and define the minimal additive backend contracts required to power it cleanly.

## Decisions

### 1. Retire `/backlog` and rename `/kpis` to Factory Metrics

#### Top-level navigation and canonical URLs

* **Five-tab navigation (`NAV_TABS`):** Remove the `Backlog` tab and rename the `KPIs` tab to **Factory Metrics**, restoring the header to five focused top-level views alongside [ADR 0017](./0017-workflow-topology-observability-and-longitudinal-progression.md)'s `Topology` view:

  | Order | Tab ID     | Label             | Canonical Path | Supports `?agent=` |
  |-------|------------|-------------------|----------------|--------------------|
  | 1     | `fleet`    | `Fleet`           | `/`            | Yes                |
  | 2     | `agents`   | `Agents`          | `/agents`      | No                 |
  | 3     | `topology` | `Topology`        | `/topology`    | Yes                |
  | 4     | `kpis`     | `Factory Metrics` | `/kpis`        | Yes                |
  | 5     | `issues`   | `Issues`          | `/issues`      | Yes                |

* **Retain `/kpis` as the canonical route URL:** Keep `/kpis` as the canonical URL while labeling the navigation tab and page heading **Factory Metrics**. Retaining `/kpis` preserves existing bookmarks, deep links, documentation references, and API path parity with `/v1/kpis/*`, and avoids introducing `/metrics`, which frequently collides with Prometheus/OpenTelemetry scrape paths or reverse-proxy deny rules on shared deployments.
* **Query-preserving `/backlog` redirect:** Remove `BacklogPage` (`webapp/src/pages/backlog/`) and route `/backlog` to a client-side `<Navigate replace />` redirect targeting `/kpis`. The redirect preserves valid global query parameters (`repo`, `agent`, `window`, `from`, `to`) via `serializeFilterState` so bookmarked links such as `/backlog?repo=timfpark/fabrica&window=7d` land cleanly on `/kpis?repo=timfpark/fabrica&window=7d`.
* **Future Phase 2 reservation:** Retiring the Phase 1 `/backlog` view leaves the `/backlog` URL space unencumbered if Phase 2 (`ledger.mode: api`, [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md)) later introduces a true upcoming prioritized Backlog view backed by `ledger_work_items` (ready work, prerequisite graphs, and priority ordering).

### 2. Three-band "State of the Factory Floor" layout on `/kpis`

**Factory Metrics** organizes all operator telemetry into three visually distinct bands with explicit temporal scope badges (`Live · right now` vs. the active global time window) so live floor state and windowed delivery analytics are never mixed silently.

#### Band 1 — Live Floor Capacity (`Live · right now`)

* **Temporal scope & live updates:** Band 1 is explicitly badged **`Live · right now`** and is unaffected by the global analytical time-window selector (`24h` / `7d` / `30d` / custom `from`–`to`). It hydrates from `conwip_capacity` on `GET /v1/kpis/summary` and triggers a debounced refresh (2s debounce) on `lifecycle.updated` and `fleet.updated` SSE frames (with automatic fallback to the shell's polling cadence when SSE is unavailable).
* **Repository-scoped capacity semantics:** Because `limits.max_active_backlog_items` is a repository-wide Stage 1 Tier 3 CONWIP gate ([ADR 0002](./0002-issue-agent-lifecycle.md)), Band 1 always reflects repository-wide floor capacity for the selected `?repo=` (or across all repositories when `All repositories` is selected). When `?agent=<actor>` is active in the global toolbar, Band 1 renders a concise inline scope note (`Floor capacity is repository-scoped; Band 2–3 metrics are filtered to <agent>`).
* **Aggregate and per-repository CONWIP utilization gauge:**
  * Displays an aggregate summary gauge at the top (when viewing `All repositories` with multiple repos) followed by one compact row per repository (or a single repository gauge when scoped to one `?repo=`).
  * Each gauge renders a **strict-CSP geometric-SVG** segmented bar (`zero inline style`, `zero SVG <text>`, semantic HTML + CSS Modules labels and docked/native `<title>` readouts per [ADR 0008](./0008-observability-web-ui-and-dashboard.md) and [ADR 0009](./0009-webapp-implementation-architecture.md)) partitioned into:
    1. **In Flight** (`in_flight_count`: `in_progress` + `awaiting_review`)
    2. **Held by Human Merge** (`awaiting_human_merge_count`: `awaiting_human_merge`, consuming a CONWIP slot until merged)
    3. **Free capacity** (`max(0, max_active_backlog_items - active_conwip)` when a cap is known)
  * **Graceful degradation & edge states:**
    * When `max_active_backlog_items` is `null` (for example, older runners that have not yet emitted the cap, or an aggregate where at least one repository lacks a reported cap), the gauge omits the percentage/free-capacity denominator and renders proportional `In Flight` vs. `Held by Human Merge` counts with a muted `Cap unreported` badge (never fabricating a cap or under-counting the aggregate denominator).
    * When `active_conwip > max_active_backlog_items` (`over_capacity: true`, for example after lowering `.fabrica/config.yml`'s cap while issues are already in flight), the bar fills to 100% with a distinct warning accent and displays `active_conwip / cap (+N over cap)`.
    * When `cap_conflict: true` (conflicting caps reported by live agents during a config rollout), a subtle non-alarming tooltip/badge notes mixed reported caps.
* **Escalated count adjacent to (outside) the CONWIP bar:** Display **`Escalated`** (`escalated_count`) in a dedicated adjacent badge/counter visually separated from the segmented CONWIP bar, making it immediately obvious that escalated issues do **not** consume a CONWIP slot.
* **Direct click-through links (no duplicated queue table):** Every non-zero (and zero-safe) count—**In Flight**, **Held by Human Merge**, and **Escalated**—links straight to `/issues`:
  * `In Flight` -> `/issues?status=in_progress,awaiting_review[&repo=<r>]`
  * `Held by Human Merge` -> `/issues?status=awaiting_human_merge[&repo=<r>]`
  * `Escalated` -> `/issues?status=escalated[&repo=<r>]`
  * On per-repository rows in `All repositories` mode, links scope `?repo=<row.repo>`; on the aggregate header, links preserve the active `?repo=` (if any). No in-flight issue queue table is duplicated on `/kpis`.

#### Band 2 — Throughput & Delivery Flow (governed by global time window)

Band 2 carries an explicit window badge reflecting the active global filter (e.g., `Window · Last 7d` or `Window · Custom range`).

1. **Adjustable time-unit throughput (`Hour` | `Day` | `Week`):**
   * **Controls:** Segmented `Hour` / `Day` / `Week` unit toggle persisted as view-local URL parameter `?bucket=hour|day|week` (omitted from the URL when equal to the active window's default). Whenever the active `[from, to]` span would exceed `366` buckets for `Hour` (for example, `30d` or a 90-day custom range), the `Hour` option is disabled with an explanatory tooltip (`Hour view supports up to 15 days`) and falls back automatically to the window's default unit.
   * **Headline delivery rate:** Displays `rate_per_bucket` formatted to one decimal place (e.g., `4.3 PRs / day`) alongside total merged PRs split cleanly into **`autonomous`** and **`human-merged`** pills (`total_autonomous_merged_prs`, `total_human_merged_prs`).
   * **Strict-CSP geometric-SVG bucketed stacked bar chart (`webapp/src/charts/ThroughputBarChart.tsx` + pure `throughputGeometry.ts`):**
     * Renders one vertical stacked bar per UTC time bucket (`autonomous_merged_prs` bottom segment, `human_merged_prs` top segment) using `<rect>` and `<line>` primitives plus native `<title>` only—zero inline `style="..."` attributes and zero SVG `<text>` elements.
     * Interactive bucket `<rect>` targets support hover, click-pinning, and keyboard focus (`role="group"` container, focusable bucket controls with `aria-pressed` and `:focus-visible` ring), updating a docked HTML `aria-live="polite"` inspector showing the UTC bucket interval, partial-bucket note when `is_partial` is true, and autonomous/human/total counts.
     * HTML + CSS Modules axis ticks (start, midpoint, end UTC labels and Y-axis max count) and an optional collapsible or concise accessible companion `DataTable` provide full screen-reader parity.
2. **Lead Time & Cycle Time percentiles:**
   * Retains the compact summary table displaying **Lead time** (`issue created to merge`) and **Cycle time** (`claim to merge`) with `Samples (n)`, `Mean`, `p50`, `p90`, and `p95`.
3. **Phase-Wait Breakdown with broken-out `Rework` bucket (Option A):**
   * Upgrades `PhaseWaitStackedBar` to render **8 strictly additive buckets** summing to 100% of sampled merged Lead Time with zero double-counting:
     1. `Pre-claim Triage` (`pre_claim_triage_wait_ms`)
     2. `Pre-claim Backlog` (`pre_claim_backlog_wait_ms`)
     3. `First-pass Execution` (`first_pass_active_agent_execution_ms`)
     4. `First-pass CI Wait` (`first_pass_remote_ci_wait_ms`)
     5. `First-pass Review Queue` (`first_pass_peer_review_queue_wait_ms`)
     6. **`Rework`** (`rework_ms`, rendered directly in the stacked bar with its own semantic CSS token and showing its `Execution / CI / Review queue` sub-attribution in the docked inspector when hovered or pinned)
     7. `Human Wait` (`human_wait_ms`)
     8. `Unattributed Gap` (`unattributed_gap_ms`)
   * Retains the pre-telemetry exclusion transparency note (`n of M merged issues with reconciled phase telemetry`) so `#241` zero-dilution protection remains visible.
   * **Explicit removals from `PhaseWaitStackedBar`:**
     * Remove the *"Rework time (orthogonal to stacked bar)"* callout (rework is now a first-class additive bar segment and table row).
     * Remove the *"Active & escalated in-flight work (excluded from merged breakdown)"* callout (superseded by Band 1 Live Floor Capacity).

#### Band 3 — Quality, Cost & CI Health (governed by global time window)

1. **Escalations & AI Spend (retained):**
   * Retains `total_ai_credits`, `credits_per_merge`, `tokens_per_merge`, and the `Escalations by reason` table (`GET /v1/kpis/summary`).
2. **Review Effectiveness & Cross-Model Calibration (retained):**
   * Retains the `(author_model, reviewer_model)` calibration table from `GET /v1/reviews/effectiveness` (`review_count`, blocking/non-blocking findings, `fixed`/`disputed`/`deferred` disposition rates, first-pass approval rate, mean rework rounds, and `review_queue_wait_ms` p50/p90).
3. **Rolling CI Baselines (retained and simplified):**
   * Retains `CiBaselinesPanel` backed by `GET /v1/baselines/ci`, grouped by `(repo, check_name, runner_label)`.
   * **Conditional post-merge columns:** Compute `hasPostMergeData = response.groups.some((g) => g.branch_context === "main")`. When `hasPostMergeData` is `false` (the default today while runners emit only `branch_context: "pr"`), render a streamlined table with columns `[Repository (when All repos)] | CI check | Runner | Duration (p50 / p90) | Samples (n) | Recent trend` and omit the empty `Post-merge main`, `p50 delta`, and dual-branch legend chrome. When `hasPostMergeData` is `true`, automatically display `Pre-merge PR (p50 / p90)`, `Post-merge main (p50 / p90)`, and `p50 delta` columns alongside the legend.
   * **Preserving other `branch_context` values (`#205`):** Non-`"pr"` / non-`"main"` groups (for example, `branch_context: "unknown"` from legacy or manually ingested records) are preserved in `pairCiBaselines` and rendered as distinct rows with their actual `branch_context` badge rather than being misclassified into `Pre-merge PR`, skewing `p50 delta`, or being silently dropped.
4. **Panels removed from the Web UI (backend contracts preserved):**
   * **Removed from `/kpis`:**
     * **Backlog Lock Health** panel
     * **Backlog parser anomaly counters** (`backlog.row_malformed`, `backlog.prerequisite_anomaly`)
     * **Rolling Command Baselines** panel (`CommandBaselinesPanel`)
   * **Backend endpoints preserved unchanged:** `GET /v1/locks/health`, `GET /v1/baselines/commands`, and `KpisSummaryResponse.{backlog_row_malformed_count, backlog_prerequisite_anomaly_count}` remain supported and OpenAPI-documented for CLI diagnostics, external automation, or a future dedicated Operations view (for example, alongside Phase 2 `github_outbox` metrics).

#### Scope-keyed async state invariant (`#201`)

All Factory Metrics data loaders (`KpisPage` summary/CONWIP, throughput chart, `ReviewEffectivenessPanel`, and `CiBaselinesPanel`) MUST key their fetched state by active route + filter scope (`repo`, `agent`, `from`, `to`, and `bucket` where applicable) per [ADR 0009](./0009-webapp-implementation-architecture.md). Changing any scope filter clears prior-scope metrics immediately and sets loading state (preventing cross-repo/cross-agent misattribution on slow or failed fetches), while in-scope periodic/SSE/manual refreshes retain last-known same-scope data alongside an inline refresh-error notice if a refresh fails.

### 3. Backend telemetry additions (ADR 0007 amendment)

#### 3.1 CONWIP cap reporting and per-repository rollup

1. **Runner heartbeat extension (additive within `telemetry_schema_version: 1`):**
   * Add optional `max_active_backlog_items: Option<u32>` (`#[serde(default, skip_serializing_if = "Option::is_none")]`) to `RunnerHeartbeatFields` in `crates/fabrica-core/src/telemetry.rs`.
   * Runners (`fabrica-runner` / `fabrica-agent`) populate `max_active_backlog_items` on every `runner.heartbeat` from `config.limits.max_active_backlog_items` (validated `>= 1` by `fabrica-core::config`).
   * Add `max_active_backlog_items: Option<u32>` to `AgentFleetStateRecord` and `FleetAgentView`. During `project_stopped`, preserve the row's prior `max_active_backlog_items` just as `polling_interval_seconds` and `heartbeat_interval_seconds` are preserved.
   * Store nullable `max_active_backlog_items INTEGER` on `agent_fleet_state` via forward-only migration `0003_conwip_cap.sql` in both SQLite and PostgreSQL.
2. **Deterministic multi-agent per-repository cap rollup:** For each repository `R` present in active `issue_lifecycles` (`in_progress`, `awaiting_review`, `awaiting_human_merge`, `escalated`) or non-offline `agent_fleet_state` rows:
   * Ignore rows where `max_active_backlog_items` is `None` or `0` so older runners without the field never poison or zero out newer runners' reported caps.
   * Partition reporting rows by effective liveness (`compute_fleet_liveness(row, now)`):
     * **Candidate pool:** all **non-offline** (`active | idle | stale | unmonitored`) reporting rows for `R`; if no non-offline runner reports a cap, fall back to all reporting (`offline`) rows for `R` so last-known capacity remains visible between `--once` runs.
   * **Conflict resolution:**
     * Empty candidate pool -> `max_active_backlog_items = None`, `cap_conflict = false`.
     * Single distinct value `V` across candidate pool -> `max_active_backlog_items = Some(V)`, `cap_conflict = false`.
     * Multiple distinct values across candidate pool (e.g., mid-rollout after editing `.fabrica/config.yml`) -> pick the value from the **most recently seen** candidate row (`max(last_seen_at)`, tie-breaking deterministically by conservative `min(value)` and then `agent` ascending), and set `cap_conflict = true` (evaluated strictly among live non-offline candidates when non-offline candidates exist, or `false` on offline-only fallback).
3. **Per-repository and aggregate CONWIP DTOs on `GET /v1/kpis/summary`:** Add an additive `conwip_capacity: ConwipCapacitySummary` field to `KpisSummaryResponse` (always repository-scoped, ignoring `?agent=`, while keeping top-level `active_conwip` and `active_work` unchanged for backwards compatibility):

   | Type                    | Fields                                                                                                                                                                                                                                               |
   |-------------------------|------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
   | `RepoConwipCapacity`    | `repo: String`, `active_conwip: u64`, `in_flight_count: u64`, `awaiting_human_merge_count: u64`, `escalated_count: u64`, `max_active_backlog_items: Option<u32>`, `cap_conflict: bool`, `over_capacity: bool`                                        |
   | `ConwipCapacitySummary` | `active_conwip: u64`, `in_flight_count: u64`, `awaiting_human_merge_count: u64`, `escalated_count: u64`, `max_active_backlog_items: Option<u64>`, `repos_with_cap: u64`, `repos_total: u64`, `over_capacity: bool`, `repos: Vec<RepoConwipCapacity>` |

   * **Reconciliation invariants:**
     * Per repo: `active_conwip == in_flight_count + awaiting_human_merge_count` (`escalated_count` is strictly excluded from `active_conwip`). `over_capacity == max_active_backlog_items.is_some_and(|cap| active_conwip > u64::from(cap))`.
     * Per repo fleet fallback: if a repo has `active_conwip == 0` in `issue_lifecycles` yet non-offline fleet rows report `sum(active_issue_count) > 0` (before the first GitHub reconciliation pass materializes lifecycles), set `in_flight_count = sum(active_issue_count)` and `active_conwip = in_flight_count`.
     * Aggregate (`ConwipCapacitySummary`): sums `active_conwip`, `in_flight_count`, `awaiting_human_merge_count`, and `escalated_count` across `repos` (sorted by `repo` ascending). Sets aggregate `max_active_backlog_items` to `Some(sum)` **only** when `repos_total > 0 && repos_with_cap == repos_total`, and `None` whenever any represented repository lacks a reported cap (so aggregate utilization is never overstated against a partial denominator).

#### 3.2 Server-side time-bucketed throughput (`GET /v1/kpis/throughput`)

`GET /v1/kpis/throughput` returns UTC time-bucketed merge counts without client-side pagination or truncation. SQLite and PostgreSQL select the merged lifecycles; `KpisQueryService::get_kpis_throughput` classifies and buckets them server-side.

* **Query parameters:**
  * `bucket`: optional `ThroughputBucketUnit` (`"hour" | "day" | "week"`). When omitted, the server selects the deterministic default for `span = to - from`: `<= 48h` -> `hour`, `> 48h && <= 45d` -> `day`, `> 45d` -> `week`.
  * `repo`: optional `<owner>/<name>` (all repositories when omitted).
  * `agent`: optional `<actor>` (filters to merged issues where `agent` participated as `author` via `issue_participants` / `owner_agent`, consistent with `GET /v1/kpis/summary`).
  * `workflow`: optional `WorkflowId` (coordinates with [ADR 0017](./0017-workflow-topology-observability-and-longitudinal-progression.md); all workflows when omitted).
  * `from`, `to`: optional RFC 3339 timestamps (defaulting to `[now - 30d, now]`; validated `from <= to`).
* **Preset window -> default `bucket` mapping:**
  * `24h` -> `hour`
  * `7d` -> `day`
  * `30d` -> `day` (providing crisp daily trend resolution with one-click toggle to `Week`)
  * Custom ranges -> `<= 48h`: `hour`; `<= 45d`: `day`; `> 45d`: `week`
* **Maximum bucket ceiling & validation:**
  * Enforce `MAX_THROUGHPUT_BUCKETS = 366` (supporting `hour` up to ~15 days / 360 hours, `day` up to 366 days / 1 full leap year, and `week` up to ~7 years).
  * If the requested `[from, to]` and `bucket` span more than `366` buckets (for example, `bucket=hour` over a 30-day or 90-day range), return **`400 Bad Request`** with an actionable validation message rather than silently clamping or truncating the window.
* **Two-step query and merge classification:** Apply the same merged-lifecycle rule as `KpisQueryService::get_kpis_summary` so non-`[bot]` `GH_TOKEN` machine users do not inflate human merge counts.
  1. `TelemetryStore::list_merged_issue_throughput_records` uses the shared recency indexes to select `issue_lifecycles` with `status = 'merged'` and `COALESCE(merged_at, closed_at, updated_at) BETWEEN from AND to`. Apply the requested repository, author, and workflow filters. With `workflow = None`, this query does not join or otherwise read `telemetry_events`.
  2. `KpisQueryService` classifies each selected lifecycle in precedence order:
     * A non-null `handoff_at` always counts as **human**, even if a runner merged the PR.
     * Otherwise, count the merge as **autonomous** if `merged_by` is missing or blank, ends in `[bot]`, or equals `owner_agent`. Trim both logins and use ASCII case-insensitive comparisons for the suffix and owner match.
     * Only if candidates remain, make one batched `TelemetryStore::list_events_for_work_items(&[events::PR_MERGED], &work_items, None)` call for their deduplicated keys. Match a runner-emitted `pr.merged` by `(repo, issue_number)`, `(repo, pr_number)` when available, or `(repo, issue_trace_id)` when nonblank. Do not restrict events to the author or time window: a peer runner can report the merge after `to`. A match counts as **autonomous**; no match counts as **human**.
* **UTC alignment, zero-fill, boundary clipping, and exact rate calculation:**
  * Buckets are contiguous **UTC-aligned half-open intervals `[bucket_start, bucket_end)`**:
    * `hour`: `YYYY-MM-DDTHH:00:00Z` (`+1 hour`)
    * `day`: `YYYY-MM-DDT00:00:00Z` (`+1 day`)
    * `week`: ISO 8601 week starting **Monday `00:00:00Z`** (`+7 days`)
  * `build_throughput_series` buckets each selected lifecycle by its effective merge timestamp, never counting merges outside `[from, to]` that share a boundary bucket. In each bucket and across the whole series, `autonomous_merged_prs = merged_prs - human_merged_prs`.
  * Generate every contiguous bucket from `floor_utc(from, bucket)` through `floor_utc(to, bucket)` inclusive server-side, **zero-filling** empty buckets (`0 / 0 / 0`), and mark leading/trailing buckets clipped by `from` or `to` with `is_partial: true`.
  * Compute headline rates (`rate_per_bucket`, `autonomous_rate_per_bucket`, `human_rate_per_bucket`) over the **exact elapsed window duration** `window_units = max((to - from) / unit_duration, 1.0)` (never dividing by the integer count of partial UTC buckets, so a rolling 24h window divides cleanly by `24.0 hours` or `1.0 day`).
* **Response DTO (`ThroughputSeriesResponse`):**

  | Type                       | Fields                                                                                                                                                                                                                                                                                            |
  |----------------------------|---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
  | `ThroughputBucket`         | `bucket_start: DateTime<Utc>`, `bucket_end: DateTime<Utc>`, `merged_prs: u64`, `autonomous_merged_prs: u64`, `human_merged_prs: u64`, `is_partial: bool`                                                                                                                                          |
  | `ThroughputSeriesResponse` | `bucket: ThroughputBucketUnit`, `from: DateTime<Utc>`, `to: DateTime<Utc>`, `total_merged_prs: u64`, `total_autonomous_merged_prs: u64`, `total_human_merged_prs: u64`, `rate_per_bucket: f64`, `autonomous_rate_per_bucket: f64`, `human_rate_per_bucket: f64`, `buckets: Vec<ThroughputBucket>` |

* **Storage indexes (Option A unified recency indexes):** Use the planner-verified `COALESCE(merged_at, closed_at, updated_at)` expression indexes added in `0005_issue_lifecycle_recency_indexes.sql` (`idx_issue_lifecycles_status_recency ON issue_lifecycles (status, COALESCE(merged_at, closed_at, updated_at) DESC, repo ASC, issue_number DESC)` for all-repository throughput and `idx_issue_lifecycles_repo_status_recency ON issue_lifecycles (repo, status, COALESCE(merged_at, closed_at, updated_at) DESC, issue_number DESC)` for `?repo=`-scoped throughput; parenthesizing `(COALESCE(...))` in PostgreSQL DDL) so a single index family serves both `GET /v1/issues` keyset pagination and `GET /v1/kpis/throughput` range scans without an unusable plain `(status, merged_at, repo)` index.

#### 3.3 Additive Option A `Rework` phase breakdown and ADR 0017 alignment

1. **Why backend per-bucket attribution is required:** `PhaseBreakdownSummary` currently exposes raw totals for `active_agent_execution_ms`, `remote_ci_wait_ms`, and `peer_review_queue_wait_ms` plus a single combined orthogonal `rework_ms`. Because the client cannot know how `rework_ms` splits across those three buckets, Option A must be computed deterministically in `crates/fabrica-core` (`decompose_issue_timeline`) and surfaced through `PhaseBreakdownSummary`.
2. **Exact non-double-counting math:** In `decompose_issue_timeline`, the non-overlapping precedence step already guarantees that `active`, `ci`, and `review_queue` intervals are mutually disjoint. Restricting each of those three disjoint interval sets to rework intervals yields:
   * **Rework sub-totals:** `rework_active_agent_execution_ms`, `rework_remote_ci_wait_ms`, and `rework_peer_review_queue_wait_ms`.
   * **Complementary first-pass sub-totals:**
     * `first_pass_active_agent_execution_ms = active_agent_execution_ms - rework_active_agent_execution_ms`
     * `first_pass_remote_ci_wait_ms = remote_ci_wait_ms - rework_remote_ci_wait_ms`
     * `first_pass_peer_review_queue_wait_ms = peer_review_queue_wait_ms - rework_peer_review_queue_wait_ms`
   * **Additive identities (for every reconciled issue `i` in the sampled cohort of merged issues with phase telemetry):**
     * `rework_active_agent_execution_ms[i] + rework_remote_ci_wait_ms[i] + rework_peer_review_queue_wait_ms[i] == rework_ms[i]` (exact identity—zero overlap).
     * `pre_claim_triage_wait_ms[i] + pre_claim_backlog_wait_ms[i] + first_pass_active_agent_execution_ms[i] + first_pass_remote_ci_wait_ms[i] + first_pass_peer_review_queue_wait_ms[i] + rework_ms[i] + human_wait_ms[i] + unattributed_gap_ms[i] == lead_time_ms[i]` (exact 100% Lead Time identity).
     * By linearity of expectation over the identical sampled cohort, the **8 additive per-issue means sum identically to the cohort's mean Lead Time** with zero double-counting.
3. **Strict alignment with [ADR 0017](./0017-workflow-topology-observability-and-longitudinal-progression.md) (`backward_loop` vs. `intra_phase_loop`):**
   * Option A's **`Rework`** bucket (`rework_ms`) represents exclusively **backward PR convergence loops** (`review_feedback`, `ci_fix`, `conflict_resolution`) across `{active_agent_execution, remote_ci_wait, peer_review_queue_wait}`—matching [ADR 0017](./0017-workflow-topology-observability-and-longitudinal-progression.md)'s `SpanPassKind::BackwardLoop` spans in those three buckets and preserving [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md)'s `rework_ms` definition verbatim.
   * **Intra-phase retries (`SpanPassKind::IntraPhaseLoop`, i.e., `local_check_retry` during initial Stage 3 `implementation`) remain inside `First-pass Execution`** rather than being folded into `Rework`, preserving [ADR 0017](./0017-workflow-topology-observability-and-longitudinal-progression.md)'s strict separation between intra-stage self-correction and cross-stage PR convergence rework (and remaining fully inspectable on `/topology` and `/issues`).
   * **Human waits (`human_wait_ms`) and inter-poll gaps (`unattributed_gap_ms`) stay in their own buckets** even when they occur during a backward loop, ensuring human response delays (such as `needs-human` or reserved-path merge handoffs) are never misattributed to agent rework.
   * Before [ADR 0017](./0017-workflow-topology-observability-and-longitudinal-progression.md)'s `0003_topology_projections.sql` lands, the rework filter is the existing `first_rework_ms` boundary in `decompose_issue_timeline`; once ADR 0017's per-span `SpanPassKind::BackwardLoop` tagging lands, the same three rework sub-totals derive directly from `PhaseSpan`s where `pass_kind == BackwardLoop`, keeping the API contract identical across both phases.
4. **Backwards-compatible DTO extension and persistence:**
   * Keep all 8 existing fields on `PhaseBreakdownSummary` (`pre_claim_triage_wait_ms`, `pre_claim_backlog_wait_ms`, `active_agent_execution_ms`, `remote_ci_wait_ms`, `peer_review_queue_wait_ms`, `human_wait_ms`, `unattributed_gap_ms`, `rework_ms`) completely unchanged for existing API consumers.
   * Add six additive `#[serde(default)]` `DurationDistribution` fields to `PhaseBreakdownSummary`:
     * `first_pass_active_agent_execution_ms`
     * `first_pass_remote_ci_wait_ms`
     * `first_pass_peer_review_queue_wait_ms`
     * `rework_active_agent_execution_ms`
     * `rework_remote_ci_wait_ms`
     * `rework_peer_review_queue_wait_ms`
   * Persist `rework_active_agent_execution_ms`, `rework_remote_ci_wait_ms`, and `rework_peer_review_queue_wait_ms` (`INTEGER NOT NULL DEFAULT 0` in SQLite; `BIGINT NOT NULL DEFAULT 0` in PostgreSQL) on `issue_lifecycles` in `0004_phase_rework_subtotals.sql` (and expose them on `TimelinePhaseBreakdown` / `IssueLifecycleSummary`). When `KpisQueryService` reads a pre-migration row where `rework_ms > 0` and all three persisted rework sub-columns are `0`, it falls back to `resolve_lifecycle_phases` so historical data renders exact Option A math seamlessly during incremental reconciliation backfill.

#### 3.4 Multi-status filtering on `GET /v1/issues`

To make Band 1's **`In Flight`** click-through (`/issues?status=in_progress,awaiting_review`) show both `in_progress` and `awaiting_review` issues in a single paginated request:

* Extend `GET /v1/issues` query parameter `status` to accept either a single `IssueLifecycleStatus` (e.g., `status=escalated`) or a comma-separated list of distinct `IssueLifecycleStatus` values (e.g., `status=in_progress,awaiting_review`), updating `IssuesQuery` (`statuses: Vec<IssueLifecycleStatus>`) and SQL filters (`l.status IN (...)`).
* Reject empty or unknown status tokens with **`400 Bad Request`**.
* Update `IssuesPage` URL parsing to support comma-separated `status` values (displaying an `In Flight` filter option alongside individual lifecycle statuses) while preserving 100% backwards compatibility with existing single-status bookmarks and API callers.

#### 3.5 Schema migrations (`0003`–`0005`), OpenAPI 3.1 parity, and crate alignment

* **Forward-only migrations (`0003_conwip_cap.sql`, `0004_phase_rework_subtotals.sql`, `0005_issue_lifecycle_recency_indexes.sql`):** Ship logically identical additive migrations across `crates/fabrica-telemetry-sqlite/migrations/` and `crates/fabrica-telemetry-postgres/migrations/`:
  1. `0003_conwip_cap.sql`: `ALTER TABLE agent_fleet_state ADD COLUMN max_active_backlog_items INTEGER;`
  2. `0004_phase_rework_subtotals.sql`: `ALTER TABLE issue_lifecycles ADD COLUMN rework_active_agent_execution_ms`, `rework_remote_ci_wait_ms`, and `rework_peer_review_queue_wait_ms` (`INTEGER NOT NULL DEFAULT 0` in SQLite; `BIGINT NOT NULL DEFAULT 0` in PostgreSQL).
  3. `0005_issue_lifecycle_recency_indexes.sql`: Option A `COALESCE(merged_at, closed_at, updated_at)` expression indexes (`idx_issue_lifecycles_recency`, `idx_issue_lifecycles_status_recency`, `idx_issue_lifecycles_repo_status_recency`, and `idx_issue_lifecycles_repo_recency`) serving both `GET /v1/issues` pagination and `GET /v1/kpis/throughput` range scans.
* **Migration sequencing note:** These migrations have zero structural dependency on [ADR 0017](./0017-workflow-topology-observability-and-longitudinal-progression.md)'s topology projections migration; ADR 0017 takes the next available sequential `schema_migrations` slot when it lands.
* **OpenAPI 3.1 and crate boundaries ([ADR 0009](./0009-webapp-implementation-architecture.md), [ADR 0012](./0012-rust-workspace-crate-architecture-and-testing.md)):**

  | Crate                              | Kind           | Responsibility for ADR 0018                                                                                                                                                                                                                                                                                 |
  |------------------------------------|----------------|-------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
  | `fabrica-core`                     | Contract       | `max_active_backlog_items` on heartbeat/fleet DTOs, `ConwipCapacitySummary` / `RepoConwipCapacity`, `ThroughputBucketUnit` / `ThroughputSeriesResponse`, Option A `PhaseBreakdownSummary` & pure `decompose_issue_timeline` rework sub-totals, `IssuesQuery` multi-status, `TelemetryStore` throughput port |
  | `fabrica-agent` / `fabrica-runner` | Implementation | Populate `max_active_backlog_items` on `runner.heartbeat` from `config.limits.max_active_backlog_items`                                                                                                                                                                                                     |
  | `fabrica-telemetry-sqlite`         | Implementation | Migrations `0003`–`0005`, persist `max_active_backlog_items` & `rework_*_ms`, `COALESCE` recency expression indexes, indexed merged-lifecycle range query, multi-status `IN (...)` issue query                                                                                                              |
  | `fabrica-telemetry-postgres`       | Implementation | Migrations `0003`–`0005`, persist `max_active_backlog_items` & `rework_*_ms`, `COALESCE` recency expression indexes, indexed merged-lifecycle range query, multi-status `IN (...)` issue query                                                                                                              |
  | `fabrica-telemetry`                | Implementation | Per-repo CONWIP cap rollup + Option A `KpisQueryService`, throughput classification and UTC bucketing, `GET /v1/kpis/throughput` handler, multi-status `IssuesQueryService`, updated `TelemetryApiDoc` OpenAPI 3.1 schemas                                                                                  |
  | `fabrica-telemetry-api`            | Binary         | Regenerated `openapi.json`, multi-backend SQLite + PostgreSQL `TelemetryStore` conformance tests for CONWIP cap persistence, bucketed throughput, Option A math, and multi-status queries                                                                                                                   |
  | `webapp/`                          | Frontend SPA   | Regenerated `schema.d.ts`, 5-tab `NAV_TABS`, `/backlog` -> `/kpis` redirect, three-band **Factory Metrics** page, `ThroughputBarChart`, 8-bucket `PhaseWaitStackedBar`, simplified `CiBaselinesPanel`                                                                                                       |

## Alternatives considered

### 1. Move canonical URL to `/metrics` with `/kpis` and `/backlog` redirecting

Renaming the route to `/metrics` would align the URL slug with **Factory Metrics**, but `/metrics` is the de facto standard path for Prometheus/OpenTelemetry metrics scrapers—many reverse proxies, load balancers, and Kubernetes ingress rules treat `/metrics` specially or block external access to it. Keeping `/kpis` as the canonical URL avoids reverse-proxy collisions in shared deployments, keeps parity with `/v1/kpis/*`, and preserves existing operator bookmarks without redirect chains.

### 2. Compute time-bucketed throughput client-side from `GET /v1/issues?status=merged`

Paginating `GET /v1/issues` from the browser to bucket merges client-side fails silently once merged volume exceeds a few pages, adds unnecessary HTTP round-trips on every filter or unit change, and forces duplicated human-merge classification logic in TypeScript. A dedicated SQL-backed `GET /v1/kpis/throughput` endpoint aggregates over an indexed column in milliseconds with zero truncation and serves CLI tools and external integrations from the same authoritative contract.

### 3. Replace raw 7-bucket fields on `PhaseBreakdownSummary` in place

Mutating existing `active_agent_execution_ms`, `remote_ci_wait_ms`, and `peer_review_queue_wait_ms` to subtract rework in place would silently change their semantics for existing `/v1/kpis/summary` consumers and break historical comparisons. Adding explicit `first_pass_*` and `rework_*` fields with `#[serde(default)]` preserves 100% backwards compatibility while giving the Factory Metrics chart and inspector exact Option A additive distributions.

### 4. Fold `intra_phase_loop` (`local_check_retry`) or `human_wait` into Option A's `Rework` bucket

Including `local_check_retry` in `Rework` would conflate normal intra-stage local check iteration with cross-stage PR convergence loops (`REQUEST_CHANGES`, `ci_fix`, `conflict_resolution`) and diverge from [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md) and [ADR 0017](./0017-workflow-topology-observability-and-longitudinal-progression.md)'s `rework_ms` definition. Folding `human_wait` during rework into `Rework` would hide human response bottlenecks inside agent rework. Keeping `Rework` scoped to `BackwardLoop` spans in `{active_agent_execution, remote_ci_wait, peer_review_queue_wait}` maintains semantic precision across every view.

### 5. Move removed operational panels immediately into a new `/ops` navigation tab

Creating a new `/ops` tab solely to house Backlog Lock Health, parser anomaly counters, and opaque `cmd:<hash>` Command Baselines would immediately re-bloat the navigation bar back to six tabs for low-signal plumbing. Retaining the backend endpoints (`/v1/locks/health`, `/v1/baselines/commands`) keeps the data accessible via CLI and API while deferring any Operations view until Phase 2 (`ledger.mode: api`) introduces higher-value operational state (such as `github_outbox` queue depth and ledger lease health).

## Consequences

* **Single cohesive operator narrative:** Operators land on **Factory Metrics** (`/kpis`) and read top-to-bottom: live floor capacity right now (Band 1), delivery pace, latency, and rework share over the selected window (Band 2), and quality, AI cost, and CI health (Band 3), with zero tab-switching between `/backlog` and `/kpis`.
* **Focused five-tab navigation:** Removing `Backlog` offsets [ADR 0017](./0017-workflow-topology-observability-and-longitudinal-progression.md)'s addition of `Topology`, keeping the top navigation bar at five focused tabs (`Fleet | Agents | Topology | Factory Metrics | Issues`).
* **Exact, transparent metrics without breaking changes:** Existing `/v1/kpis/summary`, `/v1/locks/health`, `/v1/baselines/commands`, and `/v1/issues` contracts remain backwards-compatible, while new additive fields and `GET /v1/kpis/throughput` eliminate client-side pagination gaps, unreported CONWIP denominators, and opaque orthogonal rework callouts.
* **Mixed-version pool resilience:** Older runners that do not yet emit `max_active_backlog_items` coexist cleanly with updated runners; per-repo gauges degrade gracefully when caps are absent and flag transient mid-rollout drift without misstating aggregate capacity.
* **Deferred operational plumbing UI:** Operators diagnosing `refs/fabrica/locks/backlog` contention or raw command-fingerprint baselines use `GET /v1/locks/health`, `GET /v1/baselines/commands`, or runner NDJSON logs until a future Operations view is warranted.

## Impact on existing backlog issues and follow-up delivery

### Disposition of related backlog issues

| Issue  | Title                                                                                             | Disposition                                                                                                                                                                                                                                                       |
|--------|---------------------------------------------------------------------------------------------------|-------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| `#215` | Clear stale-scope state and surface partial refresh errors in `BacklogPage`                       | **Superseded** — `BacklogPage` is retired and replaced by a `/backlog` -> `/kpis` redirect. Band 1 Live Floor Capacity on Factory Metrics implements scope-keyed state and partial-refresh errors from day one.                                                   |
| `#201` | Clear stale-scope state on filter changes across all `KpisPage` panels                            | **Absorbed** — folded directly into the Factory Metrics rebuild; every retained panel (`KpisPage`, `ThroughputBarChart`, `ReviewEffectivenessPanel`, `CiBaselinesPanel`) keys async state by active filter scope.                                                 |
| `#205` | Render non-`pr`/non-`main` `branch_context` groups separately in `/kpis` command and CI baselines | **Narrowed & absorbed** — `CommandBaselinesPanel` is removed from the UI (superseding the command-baselines portion); preserving non-`"pr"`/non-`"main"` `branch_context` badges in `CiBaselinesPanel` is folded into the simplified CI Baselines implementation. |

### Follow-up implementation stories

1. **Backend telemetry & OpenAPI contracts (`fabrica-core`, `fabrica-runner`, `fabrica-telemetry-*`, `fabrica-telemetry-api`):**
   * Emit `max_active_backlog_items` on `runner.heartbeat`; add forward-only migrations `0003_conwip_cap.sql`, `0004_phase_rework_subtotals.sql`, and `0005_issue_lifecycle_recency_indexes.sql` (Option A `COALESCE(merged_at, closed_at, updated_at)` expression indexes) in SQLite and PostgreSQL; expose `conwip_capacity` and additive Option A `PhaseBreakdownSummary` fields on `GET /v1/kpis/summary`; implement `GET /v1/kpis/throughput` filtering on `COALESCE(merged_at, closed_at, updated_at)` with `MAX_THROUGHPUT_BUCKETS = 366` and UTC zero-fill; extend `GET /v1/issues?status=` for comma-separated multi-status filtering; regenerate `openapi.json` and add multi-backend SQLite/PostgreSQL conformance tests.
2. **Observability Web UI Factory Metrics rebuild & `/backlog` retirement (`webapp/`):**
   * Regenerate `webapp/src/api/generated/schema.d.ts`; update `NAV_TABS` to five tabs (`Fleet | Agents | Topology | Factory Metrics | Issues`); retire `BacklogPage` and add query-preserving `/backlog` -> `/kpis` redirect; build the three-band **Factory Metrics** page (Band 1 live CONWIP gauge + `/issues?status=...` click-throughs, Band 2 `ThroughputBarChart` + Lead/Cycle percentiles + 8-bucket Option A `PhaseWaitStackedBar` without orthogonal rework or active-work callouts, Band 3 Escalations & AI Spend + Review Effectiveness + simplified `CiBaselinesPanel` with conditional post-merge columns and `#205` context handling); enforce scope-keyed async state across all panels (`#201`); update `IssuesPage` to support comma-separated `?status=in_progress,awaiting_review`; and add Vitest unit/component coverage.
