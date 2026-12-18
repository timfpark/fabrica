---
title: "ADR 0017: Workflow Topology Observability, Loop Attribution, and Longitudinal Issue Progression Views"
description: Defines read-side workflow topology descriptors, deterministic backward and intra-phase loop attribution, hybrid SQLite/PostgreSQL projections and /v1/topologies OpenAPI contracts, the Topology View, and the Longitudinal Issue Execution View
author: Tim Park
ms.date: 2026-12-13
ms.topic: concept
subsystems:
  - observability
  - agent
  - repo
keywords:
  - adr
  - observability
  - workflow topology
  - loop attribution
  - longitudinal progression
  - telemetry
  - webapp
  - svg
  - csp
estimated_reading_time: 16
---

## Decision summary

* Status: Accepted (2026-12-13); amends [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md) (adds read-side `TopologyDescriptor` contracts, deterministic backward/intra-phase loop attribution, additive migration `0003_topology_projections.sql` in SQLite and PostgreSQL, `GET /v1/topologies`, `GET /v1/topologies/{workflow}`, optional `workflow`/`sort` query parameters, and orthogonal loop-attribution fields on `IssueLifecycleSummary`, `PhaseSpan`, and `IssueTimelineResponse`) and [ADR 0008](./0008-observability-web-ui-and-dashboard.md) (expands the dashboard from five to six top-level views by adding the **Workflow Topology View** at `/topology` and `/topology/:workflow`, upgrades `/issues` into a **Longitudinal Issue Execution View**, and adds first-pass vs. loop-impact visualization to `/issues/:issueNumber`); amended 2026-12-13 by [ADR 0018](./0018-factory-metrics-view-and-backlog-retirement.md) (retires `Backlog` from `NAV_TABS` and renames `KPIs` to **Factory Metrics**, keeping five top-level tabs alongside `Topology`); amended 2026-12-17 by [ADR 0028](./0028-composable-workflow-topologies.md) (built-in descriptor integration); amended 2026-12-18 by [ADR 0032](./0032-delivery-efficiency-analytics.md) (prioritize issue traces, sorting and delivery analytics before the topology catalog and overlays).
* Subsystems: `observability`, `agent`, `repo`
* **Read-side topology descriptors compatible with `#129`:** Define pure, serializable `TopologyDescriptor` contracts in `crates/fabrica-core` describing a workflow's canonical `nodes[]` (ordered by forward `ordinal` and visual `lane`), directed `edges[]`, and named `loops[]` (`backward` vs. `intra_phase`), paired with built-in descriptors for `feature_delivery` (`unit_kind: "issue"`) and `security_review` (`unit_kind: "workflow_run"`, [ADR 0015](./0015-periodic-security-review-workflow-topology.md)) plus an automatic `observed_fallback` synthesizer for unrecognized `WorkflowId` values. Descriptors are strictly read-side observability metadata, never a source of executable transitions.
* **Deterministic backward and intra-phase loop attribution:** Extend the pure timeline calculator in `crates/fabrica-core` (`decompose_issue_timeline` + companion workflow-unit attribution) to derive per-stage wall-clock and active execution duration distributions, directed edge traversals, and named loop cycle distributions (`mean`, `p50`, `p90`, `p95`, and bounded `0`–`5+` cycle histograms) while strictly separating **backward loops to earlier phases** (`review_feedback`, `ci_fix`, `conflict_resolution`) from **intra-phase loops** (`local_check_retry`). Preserve [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md)'s non-double-counting 7-bucket wall-clock partition by adding an orthogonal `SpanPassKind` (`pre_claim | first_pass | backward_loop | intra_phase_loop`) and `loop_id` / `loop_cycle` metadata onto split `PhaseSpan` segments, while aligning with `#241` (excluding untracked zero-telemetry issues from distribution denominators via `has_runner_telemetry`) and `#243` (preserving pre-claim human waits, Tier 2 review queue waits, and post-merge Stage 7 separation).
* **Hybrid SQLite/PostgreSQL projections and `/v1/*` OpenAPI 3.1 contracts:** Add forward-only migration `0003_topology_projections.sql` in both `crates/fabrica-telemetry-sqlite` and `crates/fabrica-telemetry-postgres`, adding loop-attribution columns and `workflow` / `has_runner_telemetry` to `issue_lifecycles` plus three compact unit-level projection tables (`workflow_stage_executions`, `workflow_transitions`, `workflow_loop_cycles`) atomically replaced per unit during reconciliation/ingestion. Expose `GET /v1/topologies` and `GET /v1/topologies/{workflow}` (sliceable by `repo`, `agent`, `model`, `status`, `from`, `to`), add optional `workflow` filtering on existing query/SSE endpoints and keyset-paginated `sort` modes on `GET /v1/issues`, and maintain full OpenAPI 3.1 + `openapi-typescript` parity ([ADR 0009](./0009-webapp-implementation-architecture.md)).
* **Strict-CSP geometric-SVG Topology View (`/topology`, `/topology/:workflow`):** Add a sixth top-level `Topology` tab featuring a topology selector, repo/agent/model/status/time-window slicing, a deterministic layered geometric-only `<svg>` workflow graph (`zero SVG <text>`, `zero inline style`, live `fleet.updated` active-agent overlays) paired with aligned CSS Modules stage cards, named-loop callout cards with cycle-count histograms, a docked `aria-live="polite"` inspector, and companion accessible `DataTable` views.
* **Longitudinal Issue Execution View (`/issues`) and per-issue trace upgrades (`/issues/:issueNumber`):** Upgrade `/issues` with aligned horizontal dual-track geometric-SVG progression bars (7-bucket phase composition on top, aligned `first_pass` / `backward_loop` / `intra_phase_loop` strip underneath) toggleable between shared wall-clock scale and normalized `0–100%` end-to-end scale (`Cycle Time` or `Lead Time` basis) with loop-impact sorting and zero N+1 requests. Upgrade `PhaseGanttTimeline` on `/issues/:issueNumber` to visually distinguish first-pass, backward-loop cycles (with geometric cycle brackets), and intra-phase retries while migrating its interactive `<svg>` container to `role="group"` per [ADR 0009](./0009-webapp-implementation-architecture.md).
* **Bounded scalability and SSE staleness:** Bound topology queries to indexed projection tables, a 90-day maximum window, and a 10,000-unit ceiling with explicit truncation reporting; preserve O(1) keyset cursor pagination on `/v1/issues`; reuse `GET /v1/stream/events` (`fleet`, `lifecycle`, `events`) with debounced aggregate refreshes on `/topology`, in-place or stale-banner updates on `/issues`, and debounced trace reloads on `/issues/:issueNumber`.

## Context

Fabrica's Observability Web UI ([ADR 0008](./0008-observability-web-ui-and-dashboard.md), [ADR 0009](./0009-webapp-implementation-architecture.md)) currently delivers five read-only views (`Fleet`, `Agents`, `KPIs`, `Issues`, and `Backlog`) backed by [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md)'s Phase 1 `/v1/*` telemetry API and SQLite/PostgreSQL stores. `#127` (`0002_workflow.sql`) generalized `telemetry_events` and `agent_fleet_state` to persist open-ended `WorkflowId` (defaulting to `feature_delivery`) and `StageId` values, and [ADR 0015](./0015-periodic-security-review-workflow-topology.md) defined Fabrica's second workflow topology (`security_review`), with additional topologies planned under `#129`, `#135`, `#136`, and `#138`.

Operating autonomous pools across multi-stage workflows exposes two analytical blind spots that existing views cannot answer:

1. **Workflow Topology & Loop Bottlenecks:** `/kpis` reports aggregate 7-bucket phase totals and coarse `rework_ms`, but operators cannot inspect a workflow topology's stage-by-stage time profile or measure how many cycles work traverses around each loop—for example, whether PRs average four peer-review/feedback cycles before approval, how often CI-fix or `main` conflict-resolution loops fire, or how much active time disappears into intra-stage `./tools/check` retries—sliced by repository, agent, Copilot model, or time window.
2. **Longitudinal Multi-Issue Progression:** `/issues` renders a flat text table of summary totals and `/issues/:issueNumber` shows only one issue at a time. Operators cannot visually scan across executed issues to compare phase progression, identify outlier bottlenecks, and see exact loop-induced wall-clock overhead framed directly against each issue's end-to-end Lead Time and Cycle Time.

Both views depend on one missing telemetry primitive: **stage-level execution spans with deterministic directed-transition and loop-cycle attribution**. Additionally, live operational data revealed two related accuracy defects tracked in `#241` (zero-dilution of KPI phase distributions by untracked pre-telemetry issues and invisibility of active/handoff issues) and `#243` (dropped or clamped `human_wait_ms`, collapsed `peer_review_queue_wait_ms`, and Stage 7 post-merge bleed in `decompose_issue_timeline`) that the new attribution model must align with from the start.

## Decisions

### 1. Read-side workflow topology descriptors and `#129` compatibility

#### `TopologyDescriptor` contract in `crates/fabrica-core`

Define a pure, I/O-free, OpenAPI-exported **read-side topology descriptor** in `crates/fabrica-core` (never an execution engine or YAML workflow DSL):

| Field                | Type                          | Semantics                                                                                                                                                                                                                           |
|----------------------|-------------------------------|-------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| `workflow_id`        | `WorkflowId`                  | Canonical `snake_case` workflow identifier (`^[a-z][a-z0-9_-]*$`), e.g. `feature_delivery`, `security_review`.                                                                                                                      |
| `display_name`       | `String`                      | Human-readable title rendered in the Topology View selector and headers.                                                                                                                                                            |
| `description`        | `String`                      | Concise one-line description of the workflow topology's purpose.                                                                                                                                                                    |
| `descriptor_version` | `u32`                         | Schema revision (`1`), allowing additive descriptor evolution without breaking clients.                                                                                                                                             |
| `source`             | `TopologyDescriptorSource`    | `built_in` \| `observed_fallback` (read-only metadata; no `registered` variant in ADR 0028).                                                                                                                                        |
| `unit_kind`          | `TopologyUnitKind`            | `issue` (correlated by `issue_trace_id` + `issue_number`) or `workflow_run` (correlated by `workflow_run_id` per ADR 0015).                                                                                                         |
| `nodes`              | `Vec<TopologyNodeDescriptor>` | Ordered nodes with `id`, `label`, `kind` (`stage` \| `gate` \| `wait` \| `milestone`), optional `stage_id: StageId`, optional `phase_bucket: PhaseBucket`, monotonic `ordinal: u32`, and `lane` (`primary` \| `rework` \| `human`). |
| `edges`              | `Vec<TopologyEdgeDescriptor>` | Directed connectors with stable `id`, `from`, `to`, `kind` (`forward` \| `backward_loop` \| `intra_phase_loop` \| `escalation`), optional `loop_id`, and `label`.                                                                   |
| `loops`              | `Vec<TopologyLoopDescriptor>` | Named cycles with stable `id`, `label`, `kind` (`backward` \| `intra_phase`), `trigger_node`, `return_node`, `reentry_node`, and `phase_buckets`.                                                                                   |

#### Built-in catalog and observed-topology fallback

`crates/fabrica-core` ships deterministic built-in descriptors for Fabrica's accepted workflows:

1. **`feature_delivery` (`unit_kind: "issue"`, [ADR 0002](./0002-issue-agent-lifecycle.md)):**
   * **Primary spine (`lane: "primary"`):** `claim` (`milestone`, ordinal `10`) → `readiness` (`stage`, `20`) → `implementation` (`stage`, `30`) → `local_checks` (`gate`, `40`) → `remote_ci` (`wait`, `50`) → `review_queue` (`wait`, `60`) → `review` (`stage`, `70`) → `merge` (`milestone`, `80`) → `followup` (`stage`, `90`).
   * **Human lane (`lane: "human"`):** `human_gate` (`wait`, ordinal `75`, covering `needs-clarification`, `needs-human`, and Stage 6 `pr.handoff_human_merge`).
   * **Rework lane (`lane: "rework"`):** `feedback` (`stage`, ordinal `45`), `ci_fix` (`stage`, ordinal `35`), and `conflict_resolution` (`stage`, ordinal `55`).
   * **Named loops:**
     * `review_feedback` (`kind: "backward"`): `review` (`REQUEST_CHANGES`) → `feedback` → re-entry at `review` (traversing `local_checks`, `remote_ci`, and `review_queue`).
     * `ci_fix` (`kind: "backward"`): `remote_ci` (PR-attributed failure) → `ci_fix` → re-entry at `remote_ci` (via `local_checks`).
     * `conflict_resolution` (`kind: "backward"`): `merge` / `remote_ci` (`main` divergence or merge conflict) → `conflict_resolution` → re-entry at `remote_ci` (via `local_checks`).
     * `local_check_retry` (`kind: "intra_phase"`): failed deterministic runner gate (`command.completed` with `source == "runner_gate"` and `passed == false`) followed by corrective repair and re-check within the same write stage (`implementation`, `feedback`, `ci_fix`, or `conflict_resolution`).
2. **`security_review` (`unit_kind: "workflow_run"`, [ADR 0015](./0015-periodic-security-review-workflow-topology.md)):**
   * **Primary spine (`lane: "primary"`):** `security_scan` (`stage`, ordinal `10`) → `security_verify` (`stage`, ordinal `20`) → `finding_filing` (`milestone`, ordinal `30`).
   * No backward PR rework loops; any future stage-level retries surface cleanly as `intra_phase` transitions.
3. **Observed-topology fallback (`source: "observed_fallback"`):**
   * When `telemetry_events` contains a `workflow` absent from the built-in catalog (for example, a new `#129`, `#135`, `#136`, or `#138` topology deployed ahead of a telemetry-API upgrade), `crates/fabrica-telemetry` synthesizes a read-only descriptor from distinct observed `stage` values (assigned `ordinal` by median first-seen rank within each unit) and observed `stage.transition` `(from, to)` pairs—classifying `ordinal(to) < ordinal(from)` as `backward_loop` and `to == from` as `intra_phase_loop`.
4. **Forward compatibility with `#129`:**
   * [ADR 0028](./0028-composable-workflow-topologies.md) keeps descriptors in the pure `fabrica-core` built-in catalog, separate from executable transitions. Consumers read `TopologyDescriptor` without importing workflow implementations.

### 2. Deterministic loop and transition attribution

All attribution rules live as pure, deterministic functions in `crates/fabrica-core` (`decompose_issue_timeline` extended alongside a general `attribute_workflow_unit` function) so SQLite, PostgreSQL, HTTP handlers, and unit tests share one authoritative calculation.

#### Stage wall-clock vs. active execution durations

For each chronologically ordered execution unit (`(repo, issue_trace_id)` for `issue` workflows; `(repo, workflow_run_id)` for `workflow_run` workflows):

* **Active execution duration (`active_duration_ms`):** Sum of non-overlapping intervals from `copilot.completed` (`[ts - duration_ms, ts]`) and deterministic runner gates (`command.completed` with `source == "runner_gate"` or `"test_validity"`, `[ts - duration_ms, ts]`) attributed to that node visit. (`source == "test_validity"` remains excluded from `execution_baselines` per [ADR 0010](./0010-deterministic-test-validity-and-suite-integrity.md).)
* **Node wall-clock duration (`wall_clock_ms`):** Elapsed interval from node entry (`stage.transition(to = S)` or fallback `copilot.completed.ts - duration_ms`) until the next distinct node entry, terminal milestone (`merged_at` / `closed_at`), or `as_of` for active units. For wait nodes (`remote_ci`, `review_queue`, `human_gate`), `wall_clock_ms` equals the non-overlapping wait interval attributed to that visit while `active_duration_ms` is `0`.
* **Duration distributions:** Reuse `compute_duration_distribution` (count, `mean_ms`, nearest-rank `p50_ms`, `p90_ms`, `p95_ms`) across both `wall_clock_ms` and `active_duration_ms`.

#### Directed transitions and named loop cycles

A deterministic state machine walks sorted runner events and reconciled GitHub milestones for the unit:

* **Directed edge traversals:** Record a transition whenever the active node changes—driven by `stage.transition(from, to)`, `work.claimed`, `pr.opened`, `ci.run.completed`, `review.submitted`, `pr.handoff_human_merge`, `pr.merged` / `pr.merged_reconciled`, and `issue.completed` / `issue.completed_reconciled`. When `stage.transition.from` is `null` (runner restart or cross-agent handoff between author and peer reviewer), link `from_node` to the most recent prior node in the same unit trace rather than dropping the edge.
* **Backward loop cycles (`kind: "backward"`):**
  * **`review_feedback`:** Opens on `review.submitted` with `verdict == REQUEST_CHANGES` (or legacy `changes_requested`), or—if pre-telemetry capture missed the review event—on `stage.transition(to = "feedback")` / `copilot.completed(stage = "feedback")`. Closes when the subsequent `review.submitted` occurs (or at terminal timestamp / `as_of` if still open). A single `REQUEST_CHANGES` followed by `stage.transition(to = "feedback")` and `retry.checked(counter = "feedback")` belongs to **one** cycle—never double-counted across multiple correlated events. A PR approved on its first review records `0` `review_feedback` cycles.
  * **`ci_fix`:** Opens on `stage.transition(to = "ci_fix")` (or `copilot.completed(stage = "ci_fix")` when no transition event exists; correlated with preceding `ci.failure.classified` when present) and closes on the subsequent `ci.run.completed` verification (or next loop trigger / terminal timestamp / `as_of`).
  * **`conflict_resolution`:** Opens on `stage.transition(to = "conflict_resolution")` (or `copilot.completed(stage = "conflict_resolution")`) and closes on the subsequent `ci.run.completed` or merge milestone (or next loop trigger / terminal timestamp / `as_of`).
  * If a nested backward loop occurs (for example, `ci_fix` fires while converging on a `review_feedback` round), the active outer cycle hands off cleanly at the inner loop's trigger timestamp so individual loop cycle wall-clock intervals remain **mutually non-overlapping** and sum cleanly without double-counting.
* **Intra-phase loop cycles (`kind: "intra_phase"`):**
  * **`local_check_retry`:** Within any single write-stage visit (`implementation`, `feedback`, `ci_fix`, `conflict_resolution`), every failed runner gate (`command.completed` with `source == "runner_gate"` and `passed == false` or `exit_code != 0`) that is followed by a corrective `copilot.completed` or subsequent `runner_gate` execution inside the same stage visit increments `local_check_retry` by `1`. Its attributed wall-clock interval spans from the failed gate's start (`ts - duration_ms`) through the corrective retry execution until the next gate completes.
  * **Strict separation:** `local_check_retry` counts and durations are tracked exclusively under `kind: "intra_phase"` (`intra_phase_loop_cycles`, `intra_phase_loop_ms`) and are never conflated with backward PR convergence loops (`backward_loop_cycles`, `backward_loop_ms`).
  * When an intra-phase `local_check_retry` occurs inside a `feedback`, `ci_fix`, or `conflict_resolution` visit, that sub-interval stays attributed to the enclosing backward loop in `PhaseSpan.pass_kind` (preventing overlap in `cycle_time_ms`) while still recording the `local_check_retry` cycle in `workflow_loop_cycles` with its own duration so intra-stage retry metrics remain complete. When it occurs during initial `implementation`, its `PhaseSpan` segments carry `pass_kind: "intra_phase_loop"`, cleanly separating first-pass implementation from local check retries.

#### Preserving ADR 0007's non-double-counting invariant and `#241` / `#243` alignment

1. **Exact 7-bucket Lead Time invariant preserved and post-claim Cycle Time qualified:** [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md)'s seven mutually exclusive `PhaseBucket` totals (`pre_claim_triage_wait_ms`, `pre_claim_backlog_wait_ms`, `active_agent_execution_ms`, `remote_ci_wait_ms`, `peer_review_queue_wait_ms`, `human_wait_ms`, `unattributed_gap_ms`) remain strictly non-overlapping and sum identically to `lead_time_ms` (for terminal issues, or total tracked wall-clock time as of `as_of` for active issues). Because `#243` preserves pre-claim `needs-human` / `needs-clarification` wait intervals inside `human_wait_ms` (subtracting them from `pre_claim_backlog_wait_ms`), the Cycle Time sum holds specifically over **post-claim `PhaseSpan`s (`pass_kind != pre_claim`)** rather than the raw aggregate `human_wait_ms`: `active_agent_execution_ms + remote_ci_wait_ms + peer_review_queue_wait_ms + (human_wait_ms - pre_claim_human_wait_ms) + unattributed_gap_ms == cycle_time_ms` (where `pre_claim_human_wait_ms` is the sum of `human_wait` spans with `pass_kind == pre_claim`).
2. **Orthogonal `SpanPassKind` partition on `PhaseSpan`:** `decompose_issue_timeline` splits post-claim `PhaseSpan` intervals at loop boundaries and assigns every `PhaseSpan` an orthogonal `pass_kind`:
   * `pre_claim`: spans occurring before `first_claimed_at` (`pre_claim_triage_wait`, `pre_claim_backlog_wait`, and pre-claim `human_wait` per `#243`).
   * `first_pass`: post-claim spans outside any attributed backward or intra-phase loop (including Stage 6 `pr.handoff_human_merge` wait and happy-path execution/CI/review).
   * `backward_loop`: post-claim spans occurring inside an active `review_feedback`, `ci_fix`, or `conflict_resolution` cycle (carrying `loop_id` and 1-based `loop_cycle`).
   * `intra_phase_loop`: post-claim spans occurring inside an initial-pass `local_check_retry` cycle (carrying `loop_id: "local_check_retry"` and `loop_cycle`).
   * **Partition invariant:** For every issue lifecycle, `pre_claim_ms == pre_claim_triage_wait_ms + pre_claim_backlog_wait_ms + pre_claim_human_wait_ms`, `pre_claim_ms + first_pass_ms + backward_loop_ms + intra_phase_loop_ms == total_tracked_wall_clock_ms`, and `first_pass_ms + backward_loop_ms + intra_phase_loop_ms == cycle_time_ms` (for terminal claimed issues, matching the sum of all `PhaseSpan`s with `pass_kind != pre_claim`). Existing `rework_ms` and `rework_rounds` remain populated on `IssueLifecycleSummary` for backward compatibility (`rework_ms` equals the sum of `backward_loop` spans in `{active_agent_execution, remote_ci_wait, peer_review_queue_wait}`, matching ADR 0007's definition while eliminating post-merge Stage 7 bleed).
3. **Alignment with `#241` (no zero-dilution + active work visibility):**
   * `issue_lifecycles.has_runner_telemetry` records whether at least one runner event exists for the issue. Topology stage/loop distributions and per-loop cycle statistics (`mean`, `p50`, `p90`, `p95`, `cycle_histogram`) MUST evaluate **only** units with `has_runner_telemetry == true`, reporting `untracked_units_excluded` explicitly rather than pushing synthetic `0`s from pre-telemetry GitHub-only issues.
   * Topology analytics accept `status=all|completed|active` so operators can inspect live/escalated/handoff bottlenecks without contaminating completed-only baselines.
4. **Alignment with `#243` (unclamped wait intervals & Stage 7 handling):**
   * GitHub `needs-human` / `needs-clarification` wait intervals before `first_claimed_at` (or on unclaimed issues) are preserved rather than dropped or truncated to `first_claimed_at` (subtracted from `pre_claim_backlog_wait_ms` to preserve the 7-bucket Lead Time sum), tagged `pass_kind: "pre_claim"` before claim (`first_pass` or `backward_loop` after claim), and aggregated into `pre_claim_human_wait_ms` so summary queries separate pre-claim from post-claim human wait without scanning raw spans.
   * `peer_review_queue_wait_ms` on Tier 2 review claims is preserved when the first captured `work.claimed` is a review claim.
   * Stage 7 (`followup`) execution occurring after `merged_at` is recorded in `workflow_stage_executions` (for `followup` node metrics) without extending pre-merge `cycle_time_ms` or being misclassified as a backward rework loop.

### 3. Hybrid storage projections and `/v1/*` OpenAPI 3.1 contracts

#### Why hybrid projections

Scanning `telemetry_events.fields_json` on every `/v1/topologies/{workflow}` request degrades linearly with raw event volume and stalls SQLite WAL readers; conversely, rigid pre-bucketed rollup tables cannot support arbitrary combinations of `(repo, agent, model, status, from, to)`. Fabrica therefore adopts a **hybrid projection model**: materialize compact per-unit execution, transition, and loop-cycle rows during reconciliation/ingestion, and compute filtered distributions and histograms at query time over indexed projection rows.

#### Forward-only schema migration (`0003_topology_projections.sql`)

Both `crates/fabrica-telemetry-sqlite/migrations/0003_topology_projections.sql` and `crates/fabrica-telemetry-postgres/migrations/0003_topology_projections.sql` apply identical logical extensions (using `TEXT` ISO-8601 / `INTEGER` booleans in SQLite and `TIMESTAMPTZ` / `BOOLEAN` in PostgreSQL):

1. **Additive columns on `issue_lifecycles`:**
   * `workflow TEXT NOT NULL DEFAULT 'feature_delivery'`
   * `has_runner_telemetry` (`INTEGER NOT NULL DEFAULT 0` in SQLite; `BOOLEAN NOT NULL DEFAULT FALSE` in PostgreSQL)
   * `pre_claim_human_wait_ms INTEGER NOT NULL DEFAULT 0` (`BIGINT` in PostgreSQL; sum of `human_wait` spans with `pass_kind == "pre_claim"`, `0 <= pre_claim_human_wait_ms <= human_wait_ms`)
   * `first_pass_ms INTEGER NOT NULL DEFAULT 0` (`BIGINT` in PostgreSQL)
   * `backward_loop_ms INTEGER NOT NULL DEFAULT 0` (`BIGINT` in PostgreSQL)
   * `intra_phase_loop_ms INTEGER NOT NULL DEFAULT 0` (`BIGINT` in PostgreSQL)
   * `backward_loop_cycles INTEGER NOT NULL DEFAULT 0`
   * `intra_phase_loop_cycles INTEGER NOT NULL DEFAULT 0`
   * `loop_summary_json TEXT NOT NULL DEFAULT '[]'` (compact JSON array of `IssueLoopSummary` entries `{ loop_id, kind, cycles, wall_clock_ms }` so `GET /v1/issues` serves the Longitudinal View in a single indexed query with zero N+1 lookups)
   * Composite indexes for workflow filtering and keyset-paginated sorting:
     * `(workflow, updated_at DESC, repo, issue_number)`
     * `(repo, workflow, status, updated_at DESC)`
     * `(workflow, backward_loop_ms DESC, repo, issue_number)`
     * `(workflow, cycle_time_ms DESC, repo, issue_number)`
     * `(workflow, lead_time_ms DESC, repo, issue_number)`
     * `(workflow, backward_loop_cycles DESC, repo, issue_number)`
2. **New table `workflow_stage_executions`:**
   * Columns: `repo`, `workflow`, `unit_key`, `issue_number` (nullable), `visit_index`, `node_id`, `stage` (nullable), `agent` (nullable), `model` (nullable), `pass_kind`, `loop_id` (nullable), `loop_cycle` (nullable), `started_at`, `ended_at`, `wall_clock_ms`, `active_duration_ms`, `ai_credits`.
   * Primary key: `(repo, workflow, unit_key, visit_index)`.
   * Indexes: `(workflow, repo, started_at)`, `(workflow, agent, started_at)`, `(workflow, model, started_at)`, `(repo, unit_key)`.
3. **New table `workflow_transitions`:**
   * Columns: `repo`, `workflow`, `unit_key`, `issue_number` (nullable), `transition_index`, `from_node`, `to_node`, `edge_kind`, `loop_id` (nullable), `loop_cycle` (nullable), `agent` (nullable), `model` (nullable), `occurred_at`.
   * Primary key: `(repo, workflow, unit_key, transition_index)`.
   * Indexes: `(workflow, repo, occurred_at)`, `(workflow, loop_id, occurred_at)`, `(repo, unit_key)`.
4. **New table `workflow_loop_cycles`:**
   * Columns: `repo`, `workflow`, `unit_key`, `issue_number` (nullable), `loop_id`, `loop_kind`, `cycle_number`, `trigger_node`, `return_node`, `agent` (nullable), `model` (nullable), `started_at`, `ended_at`, `wall_clock_ms`, `active_duration_ms`.
   * Primary key: `(repo, workflow, unit_key, loop_id, cycle_number)`.
   * Indexes: `(workflow, repo, started_at)`, `(workflow, loop_id, started_at)`, `(workflow, agent, started_at)`, `(workflow, model, started_at)`, `(repo, unit_key)`.
5. **Atomic unit replacement and incremental backfill:**
   * Whenever the GitHub timeline reconciler (for `issue` workflows) or the ingestion projector (for `workflow_run` workflows such as `security_review`) recomputes a unit `(repo, workflow, unit_key)`, it executes a single database transaction that deletes prior projection rows for `(repo, workflow, unit_key)`, inserts the newly attributed rows into `workflow_stage_executions`, `workflow_transitions`, and `workflow_loop_cycles`, and upserts `issue_lifecycles` (when applicable).
   * After migration `0003` is applied to an existing database, the background reconciler backfills pre-existing units in bounded batches (default `100` units per pass) rather than running a long blocking startup migration.

#### New and extended `/v1/*` endpoints (OpenAPI 3.1 parity)

| Endpoint                                                                             | Query parameters                                                                                                                                           | Response / additive changes                                                                                                                                                                                                                                                                                                                                                                                                                                                                                             |
|--------------------------------------------------------------------------------------|------------------------------------------------------------------------------------------------------------------------------------------------------------|-------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| `GET /v1/topologies` *(new)*                                                         | `repo`, `from`, `to`                                                                                                                                       | `TopologiesListResponse`: `topologies[]` (`workflow_id`, `display_name`, `description`, `source`, `unit_kind`, `observed_unit_count`, `active_agent_count`, `last_activity_at`).                                                                                                                                                                                                                                                                                                                                        |
| `GET /v1/topologies/{workflow}` *(new)*                                              | `repo`, `agent`, `model`, `status` (`all` \| `completed` \| `active`), `from`, `to`                                                                        | `TopologyAnalyticsResponse`: `descriptor`, `summary` (including `units_evaluated`, `untracked_units_excluded`, `truncated`, `first_pass_rate`, `loop_time_share`), `node_metrics[]`, `edge_metrics[]`, `loop_metrics[]` (`cycles_per_unit`, `cycles_when_triggered`, `cycle_histogram` for `0`/`1`/`2`/`3`/`4`/`5+`, `wall_clock_ms_per_cycle`, `total_wall_clock_ms`, `mean_share_of_cycle_time`), and `available_models[]`. Returns `400` on invalid `WorkflowId` or window > 90d, `404` when unknown and unobserved. |
| `GET /v1/issues` *(extended)*                                                        | Adds optional `workflow` (`WorkflowId`) and `sort` (`updated_desc` \| `lead_time_desc` \| `cycle_time_desc` \| `loop_impact_desc` \| `rework_cycles_desc`) | `IssueLifecycleSummary` gains additive `workflow`, `has_runner_telemetry`, `pre_claim_human_wait_ms`, `first_pass_ms`, `backward_loop_ms`, `intra_phase_loop_ms`, `backward_loop_cycles`, `intra_phase_loop_cycles`, and `loop_breakdown: Vec<IssueLoopSummary>`.                                                                                                                                                                                                                                                       |
| `GET /v1/issues/{issue_number}/timeline` *(extended)*                                | Unchanged (`repo` required)                                                                                                                                | `PhaseSpan` gains optional `stage`, `pass_kind`, `loop_id`, `loop_cycle`; `IssueTimelineResponse` gains `transitions: Vec<WorkflowTransitionItem>` and `loop_cycles: Vec<WorkflowLoopCycleItem>`.                                                                                                                                                                                                                                                                                                                       |
| `GET /v1/kpis/summary`, `GET /v1/fleet/agents`, `GET /v1/stream/events` *(extended)* | Adds optional `workflow` (`WorkflowId`)                                                                                                                    | Filters returned metrics, fleet agents, or SSE frames to the specified workflow when provided; omitting `workflow` preserves existing multi-workflow behavior.                                                                                                                                                                                                                                                                                                                                                          |

All new routes, query parameters, and response schemas are registered in `crates/fabrica-telemetry/src/openapi.rs` (`TelemetryApiDoc`), emitted deterministically to `crates/fabrica-telemetry-api/openapi.json`, generated into `webapp/src/api/generated/schema.d.ts`, and verified in `./tools/check` ([ADR 0009](./0009-webapp-implementation-architecture.md)).

#### Crate architecture alignment ([ADR 0012](./0012-rust-workspace-crate-architecture-and-testing.md))

| Crate                        | Kind           | Responsibility for ADR 0017                                                                                                                                                                                                                                 |
|------------------------------|----------------|-------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| `fabrica-core`               | Contract       | `TopologyDescriptor` & built-in catalog, `SpanPassKind`, extended `IssueLifecycleSummary`/`PhaseSpan`/`IssueTimelineResponse`, pure `attribute_workflow_unit` & `decompose_issue_timeline` loop attribution, `TelemetryStore` projection/query port methods |
| `fabrica-telemetry-sqlite`   | Implementation | Migration `0003_topology_projections.sql`, transactional unit projection writes, indexed topology & sorted keyset issue queries                                                                                                                             |
| `fabrica-telemetry-postgres` | Implementation | Migration `0003_topology_projections.sql`, transactional unit projection writes, indexed topology & sorted keyset issue queries                                                                                                                             |
| `fabrica-telemetry`          | Implementation | Reconciler & ingestion projection wiring, `TopologyQueryService` (observed fallback + distribution aggregation), Axum routes, OpenAPI docs, `workflow` SSE filter                                                                                           |
| `fabrica-telemetry-api`      | Binary         | Regenerated `openapi.json`, multi-backend SQLite + PostgreSQL `TelemetryStore` conformance tests for topology projections & sorted pagination                                                                                                               |
| `webapp/`                    | Frontend SPA   | Generated `schema.d.ts`, `/topology` & `/topology/:workflow` view, upgraded `/issues` longitudinal view, upgraded `PhaseGanttTimeline`                                                                                                                      |

### 4. Topology View UX and strict-CSP SVG architecture

**Amendment to [ADR 0008](./0008-observability-web-ui-and-dashboard.md) Section 2:** Expand the Observability Web UI from five to **six top-level views** by adding **View 6: Workflow Topology & Loop Analytics (`/topology` and `/topology/:workflow`)**.

#### Navigation, URL state, and filter slicing

* **Top-level navigation (`NAV_TABS`):** `Fleet (/)` | `Agents (/agents)` | `Topology (/topology)` | `KPIs (/kpis)` | `Issues (/issues)` | `Backlog (/backlog)`.
* **Deep-linkable URLs:** `/topology` defaults to `feature_delivery` (or the first observed topology); `/topology/:workflow` deep-links directly to a topology (for example, `/topology/feature_delivery?repo=timfpark/fabrica&window=30d&model=claude-opus-5.5&status=completed`).
* **Global + local slicing:** `/topology` and `/topology/:workflow` participate in the global `FilterToolbar` (`Repo`, `Agent`, `Window` / custom `from`–`to`) and add view-local URL-backed controls for **Topology** (populated from `GET /v1/topologies`), **Model** (`?model=`, populated from `available_models`), and **Lifecycle scope** (`?status=all|completed|active`). All async state is keyed by full route + filter scope with abort/sequence guards per [ADR 0009](./0009-webapp-implementation-architecture.md).

#### Strict-CSP geometric-SVG + HTML-chrome architecture

All Topology View graphics strictly obey [ADR 0008](./0008-observability-web-ui-and-dashboard.md)'s `style-src 'self'` CSP and [ADR 0009](./0009-webapp-implementation-architecture.md)'s zero-inline-style, zero-SVG-`<text>` visualization rules:

* **Deterministic layered layout (`webapp/src/charts/topologyGraphGeometry.ts`):** Pure, unit-tested TypeScript geometry maps `TopologyDescriptor.nodes[]` deterministically onto a fixed-ratio SVG `viewBox` using `ordinal` (left-to-right column) and `lane` (human wait row above, primary spine row in the center, rework loop row below)—requiring zero force simulation and zero third-party graph libraries.
* **Strictly geometric `<svg role="group" aria-label="...">`:**
  * Renders node boxes (`<rect>`), proportional inner active-vs-wait fill bars (`<rect>`), forward connectors (`<path>` + `<polygon>` arrowheads), routed backward loop arcs (`<path>`), compact intra-phase self-loop arcs (`<path>`), live active-agent pulse rings (`<circle>` driven by live `fleet.updated` state from `ShellContext`), and native `<title>` tooltips.
  * Encodes node time-spend intensity via discrete CSS Module heat-tier classes (`timeTier0`–`timeTier4` mapped from `wall_clock_share`) and edge/loop frequency via discrete stroke-weight classes (`edgeWeight0`–`edgeWeight4`) plus semantic CSS custom property tokens in `tokens.css` (`prefers-color-scheme` light/dark compliant)—emitting **zero** inline `style="..."` attributes and **zero** SVG `<text>` elements.
  * Every node and loop arc includes a focusable interactive target (`tabIndex={0}`, `role="button"`, `aria-pressed`, wide hit-area `<path>` for loop arcs, and visible `:focus-visible` ring via CSS Modules; `Enter`/`Space` pins or unpins inspection).
* **Semantic HTML + CSS Modules chrome (no positioned inline-style overlays):**
  * **Topology Summary Strip:** Tracked units evaluated (with explicit note if untracked pre-telemetry units were excluded or results were capped), first-pass completion rate, mean Cycle Time, mean backward-loop impact, mean intra-phase retry time, and loop share of Cycle Time.
  * **Stage Time Breakdown Strip (CSS Grid):** Ordered cards corresponding 1:1 to topology nodes showing label, visit count, `wall_clock_ms` p50/mean, `active_duration_ms` p50/mean, share of total time, and active live agents; hovering/focusing/clicking synchronizes selection bidirectionally with the SVG diagram.
  * **Named Loop Callout Grid:** One semantic HTML card per loop (`Review → Feedback`, `CI Fix`, `Conflict Resolution`, `Local Check Retry`) displaying loop kind badge (`Backward` vs. `Intra-phase`), trigger rate (`% of issues`), `mean` / `p50` / `p90` cycles, per-cycle and total wall-clock impact, and a compact geometric-SVG **cycle-count histogram** (`0`, `1`, `2`, `3`, `4`, `5+` cycles) linking selection bidirectionally to the corresponding SVG loop arc.
  * **Docked Inspector (`aria-live="polite"`) & Companion `DataTable`s:** Hovering, focusing, or pinning any node or loop populates a docked inspector with full duration percentiles, AI credits, and cycle breakdown; companion accessible `DataTable` panels list all node and loop metrics in full tabular form.

### 5. Longitudinal Issue Execution View (`/issues`) and per-issue trace upgrades (`/issues/:issueNumber`)

#### Upgraded `/issues`: Longitudinal Issue Execution View

**Amendment to [ADR 0008](./0008-observability-web-ui-and-dashboard.md) Section 2 (View 4):** Upgrade `/issues` from a plain tabular index into a **Longitudinal Issue Execution View** while preserving all existing URL query parameters (`?repo=`, `?agent=`, `?status=`, `?role=`, `?window=`, `?from=`, `?to=`):

* **URL-backed longitudinal controls:**
  * **Scale toggle (`?scale=wall_clock|normalized`, default `wall_clock`):**
    * `wall_clock` (Shared Wall-Clock Scale): Aligns all displayed issue rows on a shared `[0, max_displayed_ms]` axis with HTML axis tick labels so high-latency and high-loop issues stand out visually against fast first-pass issues.
    * `normalized` (Normalized `0–100%` E2E Scale): Scales every issue row to full `0–100%` width so operators can compare phase proportions and loop share across issues of vastly different sizes.
  * **Time-basis toggle (`?basis=cycle|lead`, default `cycle`):** Switches between post-claim **Cycle Time** (built exclusively from post-claim phase totals—`active_agent_execution_ms`, `remote_ci_wait_ms`, `peer_review_queue_wait_ms`, `human_wait_ms - pre_claim_human_wait_ms`, and `unattributed_gap_ms`—preventing pre-claim triage, backlog, or human waits from compressing or over-extending active execution and loop bars) and full **Lead Time** (all 7 buckets from issue creation to merge/close, splitting `human_wait_ms` into `pre_claim_human_wait_ms` before claim and `human_wait_ms - pre_claim_human_wait_ms` after claim).
  * **Sort selector (`?sort=updated_desc|loop_impact_desc|rework_cycles_desc|cycle_time_desc|lead_time_desc`, default `updated_desc`):** Delegates sorting to `GET /v1/issues?sort=...` so keyset pagination orders across the entire filtered dataset rather than only the current page.
* **Aligned horizontal dual-track geometric-SVG rows (`LongitudinalIssuesChart` + `longitudinalIssuesGeometry.ts`):**
  * Each row displays semantic HTML metadata on the left (Issue `#N` deep link to `/issues/:issueNumber?repo=...`, `RepoBadge` in All-repos mode, lifecycle status pill, and compact loop-cycle chips such as `3× review · 1× ci`), a strictly geometric `<svg role="group">` bar in the center (zero SVG `<text>`, zero inline `style`, minimum visible segment width clamped via pure TypeScript geometry), and semantic HTML readouts on the right (total Cycle/Lead Time and loop impact `+Xh Ym (Z%)`).
  * **Dual-track non-double-counting encoding:**
    * **Upper track (Phase Progression):** Non-overlapping ADR 0007 phase buckets in canonical `tokens.css` phase classes. In `cycle` basis, renders only post-claim phase totals (using `human_wait_ms - pre_claim_human_wait_ms`) so the upper track sums identically to `cycle_time_ms`; in `lead` basis, renders pre-claim buckets (`pre_claim_triage_wait_ms`, `pre_claim_backlog_wait_ms`, `pre_claim_human_wait_ms`) followed by the post-claim buckets.
    * **Lower slim track (First-Pass vs. Loop Impact):** Aligned on the exact same horizontal scale underneath the post-claim span (at offset `0` in `cycle` basis and offset `pre_claim_triage_wait_ms + pre_claim_backlog_wait_ms + pre_claim_human_wait_ms` in `lead` basis), partitioning post-claim time into `first_pass_ms`, `backward_loop_ms`, and `intra_phase_loop_ms` so both tracks align identically and loop-induced wall-clock overhead is legible alongside phase time without ever double-counting stacked bars.
  * **Untracked issue honesty (`#241`):** Rows with `has_runner_telemetry == false` display an explicit muted "No runner telemetry" bar state rather than misleading zero-execution bars.
  * **Docked inspector & accessible companion `DataTable`:** Hovering, focusing, or clicking any issue row updates a docked `aria-live="polite"` inspector detailing the 7 phase buckets (separating `pre_claim_human_wait_ms` from post-claim human wait when present), `first_pass_ms`, `backward_loop_ms`, `intra_phase_loop_ms`, per-loop cycle counts (`loop_breakdown`), AI credits, and an "Open trace" link; a companion accessible `DataTable` exposes all columns for keyboard and screen-reader users.

#### Upgraded `/issues/:issueNumber`: Per-Issue Trace Loop Attribution (`PhaseGanttTimeline`)

Upgrade `PhaseGanttTimeline` (`webapp/src/charts/PhaseGanttTimeline.tsx` and `phaseGanttGeometry.ts`) to consume extended `PhaseSpan` (`stage`, `pass_kind`, `loop_id`, `loop_cycle`) and `IssueTimelineResponse` (`transitions`, `loop_cycles`):

* **Distinguish first-pass vs. backward vs. intra-phase loop spans:**
  * `first_pass` and `pre_claim` spans keep their canonical phase-bucket fills.
  * `backward_loop` spans render over a subtle loop-highlight backdrop band with a distinct CSS Module accent border class and geometric cycle-bracket `<path>` markers above the timeline grouping each loop cycle (`review_feedback #1`, `ci_fix #1`, etc.).
  * `intra_phase_loop` spans render with a distinct lower accent marker band beneath the active execution bar so local check retries remain visually distinct from backward PR review/CI loops.
* **Loop Attribution Summary & Inspector:** Add a summary strip above the Gantt timeline reporting `First-pass time`, `Backward loop time` (plus `% of Cycle Time` and cycle count), and `Intra-phase retry time` (plus retry count). Focusing or pinning any span or loop bracket displays its `pass_kind`, `loop_id`, `loop_cycle`, `stage`, and contributing agents in the docked inspector and visually highlights correlated rows in the unified chronological event trace.
* **ADR 0009 ARIA compliance fix:** Replace `<svg role="img">` on interactive `PhaseGanttTimeline` with `<svg role="group" aria-label="...">` so focusable `<rect tabIndex={0}>` and loop-bracket controls remain fully exposed to assistive technology per [ADR 0009](./0009-webapp-implementation-architecture.md) Section 4.

### 6. Query scalability, pagination, and SSE behavior

#### Bounded query cost in SQLite and PostgreSQL

* **No raw-event JSON scans on analytics reads:** `/v1/topologies` and `/v1/topologies/{workflow}` read exclusively from indexed projection tables (`workflow_stage_executions`, `workflow_transitions`, `workflow_loop_cycles`, `issue_lifecycles`), keeping query latency bounded even across hundreds of thousands of `telemetry_events` rows.
* **Explicit time-window and unit ceilings:** `/v1/topologies/{workflow}` defaults to a 7-day window, rejects ranges exceeding `90` days with `400 Bad Request`, and caps per-request evaluation at `10,000` most-recent units (`MAX_TOPOLOGY_UNITS`), setting `summary.truncated = true` when the cap is hit so SQLite WAL readers never starve concurrent runner ingestion.
* **Single-query Longitudinal View with keyset pagination:** `GET /v1/issues` serves all 7 phase buckets plus `pre_claim_human_wait_ms`, `first_pass_ms`, `backward_loop_ms`, `intra_phase_loop_ms`, and `loop_breakdown` directly from `issue_lifecycles` in one indexed query (default `limit=25`, max `100`). Every `sort` mode uses an opaque base64url keyset cursor encoding `(sort_key, repo, issue_number)` (never `OFFSET`) backed by composite indexes in both SQLite and PostgreSQL.

#### Live SSE refresh and staleness behavior

Reuse `GET /v1/stream/events?topics=fleet,lifecycle,events` (adding optional `&workflow=<WorkflowId>` filtering) with view-appropriate update semantics:

* **`/topology` and `/topology/:workflow`:**
  * **Live fleet overlay:** Apply `fleet.updated` frames immediately in memory to render live active-agent counts on matching topology nodes with zero extra REST traffic.
  * **Debounced aggregate refresh:** Do **not** attempt incremental client-side percentile math on SSE frames. When `lifecycle.updated` or a matching workflow transition/completion `telemetry.event` arrives, schedule a coalesced background REST refresh of `GET /v1/topologies/{workflow}` debounced to at most once every `15s` while the tab is visible (paused while `document.visibilityState === "hidden"` per [ADR 0008](./0008-observability-web-ui-and-dashboard.md)), recomputing rolling preset `timeBounds` on refresh, poll, and `stream.resync_required` per [ADR 0009](./0009-webapp-implementation-architecture.md).
* **`/issues` (Longitudinal View):**
  * On `lifecycle.updated`, update visible issue bars in place when the updated issue is already rendered (or prepend when `sort=updated_desc` and filters match), recomputing shared wall-clock axis bounds cleanly. Under non-recency sorts (`loop_impact_desc`, `cycle_time_desc`, etc.), surface a non-intrusive "Updates available — Refresh" banner when out-of-page rows change so the chart never reshuffles unexpectedly while an operator is inspecting a row.
* **`/issues/:issueNumber` (Per-Issue Trace):**
  * Preserve existing debounced REST reload of `GET /v1/issues/{n}/timeline?repo=...` when `lifecycle.updated` matches `(repo, issue_number)` so `phase_spans`, `transitions`, and `loop_cycles` stay authoritative.

## Alternatives considered

### 1. Derive topology and loop metrics purely on read from `telemetry_events`

* **Pros:** Zero new SQL migrations or projection tables; schema changes require no backfill.
* **Cons:** Every `/v1/topologies/{workflow}` request across a 30-day multi-repo window must fetch, sort, and JSON-parse tens of thousands of `telemetry_events` rows, causing high CPU/memory spikes and SQLite WAL read-lock pressure; also forces N+1 event scans to populate loop impact columns on `/v1/issues`.
* **Decision:** Rejected. Materializing compact unit-level projection rows (`workflow_stage_executions`, `workflow_transitions`, `workflow_loop_cycles`, plus summary columns on `issue_lifecycles`) keeps analytics queries indexed and fast while preserving arbitrary slicing.

### 2. Pre-aggregate fixed hourly/daily rollup tables in SQL

* **Pros:** Constant-time queries over arbitrarily long time windows.
* **Cons:** Cannot compute exact nearest-rank percentiles (`p50`, `p90`, `p95`) or slice dynamically across arbitrary combinations of `(repo, agent, model, status, custom from/to)` without combinatorial explosion or approximate sketches (`t-digest`/`HDRHistogram`).
* **Decision:** Rejected for current factory scale (`<= 10,000` units per 90-day window). Unit-level projection tables deliver exact percentiles and flexible multi-dimensional filtering with minimal storage overhead; pre-aggregated rollups can be added later if factory volume exceeds 100k units/quarter.

### 3. Add a separate 8th `PhaseBucket` for `rework` / `loops`

* **Pros:** Makes loop time visible in existing single-track stacked bars.
* **Cons:** Breaks [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md)'s fundamental non-double-counting invariant (because loop time is simultaneously `active_agent_execution`, `remote_ci_wait`, `peer_review_queue_wait`, or `human_wait`), forcing either hidden phase time or bars that sum to more than 100% of Lead/Cycle Time.
* **Decision:** Rejected. Tagging `PhaseSpan` with an orthogonal `SpanPassKind` (`pre_claim | first_pass | backward_loop | intra_phase_loop`) and rendering a dual-track longitudinal bar preserves exact 7-bucket totals while exposing exact loop wall-clock impact.

### 4. Wait for `#129` (Composable Workflow Topologies) before designing topology observability

* **Pros:** Avoids designing a descriptor before `#129`'s execution model is finalized.
* **Cons:** Blocks high-value observability for `feature_delivery` (already running in production) and `security_review` ([ADR 0015](./0015-periodic-security-review-workflow-topology.md)), and deprives `#129` of real operational loop/bottleneck data.
* **Decision:** Rejected. Defining a minimal read-side `TopologyDescriptor` with built-in catalog + `observed_fallback` delivers immediate value today and gives `#129` a clean, stable observability target.

### 5. Use an off-the-shelf graph/chart library (Cytoscape, Mermaid, D3-selection, Recharts, ECharts)

* **Pros:** Out-of-the-box graph layout and tooltip widgets.
* **Cons:** Violates [ADR 0008](./0008-observability-web-ui-and-dashboard.md)'s strict `style-src 'self'` CSP (many libraries inject inline `style="..."` or `<style>` tags), bloats the embedded `rust-embed` bundle, and conflicts with [ADR 0009](./0009-webapp-implementation-architecture.md)'s strict geometric-SVG + HTML-chrome + Oxlint rules.
* **Decision:** Rejected. Deterministic pure-TypeScript layered layout (`topologyGraphGeometry.ts`, `longitudinalIssuesGeometry.ts`) produces crisp, predictable, accessible, zero-dependency visualizations that test deterministically in Vitest + `jsdom`.

## Consequences

### Positive

* **Actionable bottleneck visibility:** Operators can immediately quantify where time accumulates across workflow stages and how many cycles PRs traverse around peer review, CI repair, conflict resolution, and local check retries—sliced by repo, agent, model, and time window.
* **Multi-issue longitudinal comparison:** Upgrading `/issues` lets operators compare phase progression and loop-induced wall-clock overhead across dozens of issues at a glance under both shared wall-clock and normalized `0–100%` scales with zero N+1 requests.
* **Zero double-counting and honest denominators:** Orthogonal `SpanPassKind` preserves [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md)'s 7-bucket wall-clock partition, while `has_runner_telemetry` prevents `#241` zero-dilution from pre-telemetry issues.
* **Future-proof for multi-topology factories:** Built-in descriptors (`feature_delivery`, `security_review`) plus `observed_fallback` allow `#129`, `#135`, `#136`, and `#138` workflows to appear in the Topology View automatically without breaking schema or UI changes.
* **Strict CSP and accessibility preserved:** Geometric-only `<svg>` + semantic HTML/CSS Modules chrome + companion `DataTable` views uphold `style-src 'self'` and WCAG keyboard/ARIA invariants across all new and upgraded views.

### Trade-offs and costs

* **Additional write-path projection work and storage:** Reconciling each issue now replaces unit rows in three projection tables (`workflow_stage_executions`, `workflow_transitions`, `workflow_loop_cycles`), adding modest write volume and ~1–3 KiB per tracked issue in SQLite/PostgreSQL.
* **Historical backfill delay on upgrade:** Pre-existing telemetry databases populate new projection tables incrementally via bounded background reconciler batches rather than instantaneously at startup; until backfill completes, historical issues retain valid 7-bucket totals while loop metrics populate progressively.
* **Heuristic edge inference on partial traces:** Issues whose earliest events occurred before telemetry shipping started or across dropped ring-buffer windows may have inferred transitions (`from: null` linked to prior observed node) or partial cycle counts; `has_runner_telemetry` and explicit `unattributed_gap_ms` keep those limitations transparent.

### Revisit triggers

* Introduce pre-aggregated time-bucketed rollup tables if a single factory deployment routinely exceeds `10,000` workflow units within a 90-day window and triggers `summary.truncated = true`.
* Defer `registered`: `#129` uses `built_in` and `observed_fallback` only. Neither source is executable.
* Add Playwright + `@axe-core/playwright` visual/accessibility assertions covering `/topology`, longitudinal `/issues`, and upgraded `/issues/:issueNumber` once `#124` lands.

## Follow-up decisions

The following concrete, independently deliverable implementation stories execute this ADR and should be filed as individual `needs-triage` GitHub issues (per [ADR 0002](./0002-issue-agent-lifecycle.md)) for human triage and backlog ordering:

1. **Backend loop/transition attribution engine, SQLite/PostgreSQL projections, and `/v1/topologies*` OpenAPI contracts (`fabrica-core`, `fabrica-telemetry*`, `fabrica-telemetry-api`):**
   * Add `TopologyDescriptor` types and built-in `feature_delivery` / `security_review` descriptors, `SpanPassKind`, and pure deterministic stage/transition/loop attribution (`attribute_workflow_unit` and extended `decompose_issue_timeline` aligned with `#241` and `#243`) in `crates/fabrica-core`.
   * Add forward-only migration `0003_topology_projections.sql` and transactional unit projection storage + indexed queries in `crates/fabrica-telemetry-sqlite` and `crates/fabrica-telemetry-postgres` with cross-backend `TelemetryStore` conformance tests in `crates/fabrica-telemetry-api/tests/`.
   * Implement `TopologyQueryService` (including `observed_fallback`, 90-day / 10,000-unit bounds, and `has_runner_telemetry` zero-dilution exclusion), `GET /v1/topologies`, `GET /v1/topologies/{workflow}`, optional `workflow` filtering across query/SSE routes, keyset-paginated `sort` modes on `GET /v1/issues`, incremental reconciler backfill, and updated `openapi.json` / `webapp/src/api/generated/schema.d.ts`.
2. **Observability Web UI — Workflow Topology View (`/topology` and `/topology/:workflow` in `webapp/`):**
   * Add the sixth top-level `Topology` navigation tab (`TopNavBar`, `routes.ts`, `App.tsx`) with URL-backed topology, repo, agent, model, lifecycle-status, and time-window slicing.
   * Implement `topologyGraphGeometry.ts` and `WorkflowTopologyGraph` using strict-CSP geometric-only `<svg role="group">` (zero SVG `<text>`, zero inline `style`, live `fleet.updated` active-agent node overlays) paired with aligned CSS Modules stage breakdown cards, named-loop callout cards with cycle-count histograms, a docked `aria-live="polite"` inspector, companion accessible `DataTable` views, debounced SSE refresh, and Vitest component/geometry tests.
3. **Observability Web UI — Longitudinal Issue Execution View (`/issues` in `webapp/`):**
   * Upgrade `/issues` with URL-backed scale (`wall_clock` vs. `normalized` 0–100%), time-basis (`cycle` vs. `lead`), and server-backed sort (`updated_desc`, `loop_impact_desc`, `rework_cycles_desc`, `cycle_time_desc`, `lead_time_desc`) controls.
   * Implement `longitudinalIssuesGeometry.ts` and `LongitudinalIssuesChart` rendering aligned dual-track geometric-SVG bars (7-bucket phase composition + aligned `first_pass` / `backward_loop` / `intra_phase_loop` attribution strip), untracked pre-telemetry row indicators, docked inspector, companion `DataTable`, SSE in-place/stale-banner updates, and Vitest tests.
4. **Observability Web UI — Enhanced Per-Issue Trace Loop-Impact Visualization (`/issues/:issueNumber` in `webapp/`):**
   * Upgrade `PhaseGanttTimeline` and `phaseGanttGeometry.ts` to render `first_pass`, `backward_loop` (with geometric cycle-bracket markers), and `intra_phase_loop` spans, add the Loop Attribution Summary strip and trace-row highlight correlation on `/issues/:issueNumber`, migrate interactive `<svg>` to `role="group"` per [ADR 0009](./0009-webapp-implementation-architecture.md), and add focused Vitest tests.
