---
title: fabrica-telemetry
description: Implementation crate providing idempotent telemetry ingestion, live fleet liveness projection, and rolling execution baseline projection
author: Tim Park
ms.date: 2026-12-11
ms.topic: reference
keywords:
  - rust
  - implementation
  - telemetry
  - ingestion
  - fleet
  - baselines
estimated_reading_time: 1
---

## Overview

* **Crate kind:** Implementation (library only)
* **Workspace dependencies:** `fabrica-core`

`fabrica-telemetry` owns Fabrica's storage-agnostic telemetry ingestion and projection services per [ADR 0007](../../docs/adrs/0007-telemetry-database-state-ledger-and-outbox.md), programmed strictly against `fabrica-core::TelemetryStore` with zero database driver dependencies:

* `ingestion`: Idempotent event batch (`LogRecord`), metric batch (`MetricRecord`), and raw NDJSON line ingestion enforcing 64 KiB payload bounds, `telemetry_schema_version == 1`, defensive pattern-based secret scrubbing, and `issue_participants` (`author`/`reviewer`) projection.
* `webhook`: [ADR 0024](../../docs/adrs/0024-github-app-webhooks.md) `normalize_webhook` decodes an already authenticated GitHub App delivery. It rejects malformed or mismatched event shapes without echoing input. Pings, unrelated actions and `fabrica/*` Check Runs return no work.
  * Issue, comment, PR and review changes hint at discovery. Completed Check Runs, Check Suites and workflow runs hint at CI. An ambiguous PR list leaves the PR unset. Only GitHub timestamps and explicit identifiers supply timeline evidence.
  * The receiver must verify the signature before decoding and check the installation, repository ID and name against its allowlist before accepting work. This module does not enable an endpoint, provision hooks, persist or broadcast receipts, or change runner polling.
* `fleet`: Deterministic `agent_fleet_state` snapshot projection from `runner.heartbeat` and `runner.stopped` events plus query-time liveness classification (`active`, `idle`, `stale`, `offline`, `unmonitored`) with optional `repo` and `agent` filtering.
* `escalations`: Shared [work-level escalation query](#work-level-escalations) for Fleet and Issues, independent of liveness and windowed KPI counts.
* `agents`: Cross-repo and single-repo agent analytical query service (`GET /v1/agents` roster and `GET /v1/agents/{agent}/activity` drill-down with rolled-up liveness, per-repo and aggregate metrics, participated issues joined with `issue_lifecycles`, and cursor-paginated event feeds).
* `baselines`: Deterministic `execution_baselines` projection from `command.completed`, `ci.check.completed`, and `ci.run.completed` events plus rolling command and CI baseline queries.
* `reconciler`: Read-only background `GitHubTimelineReconciler` programmed against `TelemetryStore` and `GitHubTimelineClient` (default 60s active/handoff poll, 300s sweep) supporting explicit repository allowlists or dynamic telemetry-driven discovery, deduplicating milestones into `github_timeline_events`, emitting synthetic `pr.merged_reconciled` / `issue.completed_reconciled` close-out events for Stage 6 human-merged PRs, and materializing `issue_lifecycles` via `fabrica-core`'s wall-clock phase-decomposition calculator.
  * Without an allowlist, discovery combines fleet, lifecycle, participant and original PR escalation evidence. `list_known_repos` covers different sources. Discovery and active polling follow bounded lifecycle pages until the cursor is exhausted. A store error or an empty or repeated cursor aborts the pass before polling GitHub.
  * Active polling includes participant-only work and merged issues awaiting closure. It skips GitHub reads for closed issues and completed merges unless a timeline read reported incomplete PR linkage. Direct reconciliation reads one `(repo, issue_number)` key. Sweeps batch only the returned non-backlog keys. Both reuse stored evidence on `304 Not Modified`.
  * For a thread with provisional webhook transitions, reconciliation requests the timeline without a cached validator. A `304`, incomplete history or failed transaction leaves the repair discoverable. Complete REST coverage replaces earlier provisional facts atomically, preserving simultaneous and later evidence. Removing a PR blocker also refreshes linked terminal work. Repair discovery does not add a polling schedule or receipt worker.
  * When an escalation PR gains or corrects blocker or merge evidence, the poll rebuilds linked terminal issues from stored timelines without waiting for an issue update. It publishes changed lifecycles only after persistence. Failed refreshes remain pending in memory across polls, including `304` responses and recorded PR merges.
  * The reconciler tracks incomplete linkage in memory independently of REST ETags and sweep checkpoints. Each active pass retries up to 10 terminal issues per repository, at most 10 times per issue. Persisting an authoritative result or excluding a backlog issue clears the retry. Exhaustion logs a warning; a later sweep can still reconcile an updated issue.
  * PR snapshot ETags are scoped to each repository, issue and PR. New or restored links fetch the full snapshot. Unchanged links use conditional requests once the lifecycle records the matching PR and its opening time.
  * Each repository keeps its sweep `since` boundary and list ETag together in memory. If any issue fails, healthy writes stand and the next scheduled sweep retries the same window, even on the first pass. Only a complete pass or `304 Not Modified` advances the boundary to the sweep start minus 30 seconds.
* `issues`: Read-only query service for `GET /v1/issues` (single-repo, all-repo, single or comma-separated multi-status filtering, agent/role slicing, time-range, and cursor pagination) and `GET /v1/issues/{issue_number}/timeline` (joining runner events, GitHub milestones, `decompose_issue_timeline` phase spans, transitions, loop cycles, and per-`(stage, model, reasoning_effort, context_tier)` breakdowns). Missing and null settings group together, separately from explicit values such as `default` and `none`.
  * The timeline reports `post_escalation_requeue_ms` as a subset of `summary.unattributed_gap_ms`. It defaults to zero without evidence and is not persisted on issue lifecycles.
* `test_support`: Test-only `InMemoryTelemetryStore` reference implementation of ADR 0017 atomic unit replacement, indexed workflow-run events, bounded backfill discovery, and scoped projection queries. The `test-support` feature exports the store for binary-hosted conformance tests.
  * ADR 0024 receipt operations use separate pending deliveries and completed keys to model duplicate suppression, attempt tracking, payload purge and retention without a database.
* `kpis`: Read-only analytical query service for `GET /v1/kpis/summary` (merge throughput, human-merged PRs from handoffs/reconciled events/non-bot `merged_by` while excluding autonomous merges without `handoff_at` that have a runner-emitted `pr.merged` event or case-insensitive `merged_by == owner_agent` match for `GH_TOKEN` machine-user pools, lead/cycle time distributions, 7-bucket phase breakdown plus orthogonal `rework_ms` and additive Option A `first_pass_*`/`rework_*` sub-totals per ADR 0018 §3.3 with pre-migration fallback—zeroing unattributable `rework_ms` when raw events are missing/pruned so `first_pass_* == raw_*` and Option A's 8 buckets sum to 100% of Lead Time without double-counting, sampled over merged issues with reconciled post-claim telemetry to prevent zero-dilution, live cumulative `active_work` agent execution and human wait across in-flight/escalated lifecycles, escalations by reason, AI spend per merge, active CONWIP, repository-scoped live `conwip_capacity` rollups per ADR 0018 §3.1, and backlog anomaly counts) and `GET /v1/kpis/throughput` (server-side UTC time-bucketed `hour`/`day`/`week` autonomous vs. human-merged PR throughput series with deterministic default bucketing, contiguous zero-filling, `is_partial` boundary flags, `366`-bucket ceiling validation, and exact elapsed-window rates per ADR 0018 §3.2) across single-repo, all-repo, per-agent, and per-workflow slices.
  * `phase_breakdown.copilot_llm_ms` and `local_checks_ms` are non-additive diagnostics. Each sums measured completions across all passes (including rework) per tracked merge, even when execution predates the reporting window. Missing measurements are omitted independently, not counted as zero.
* `locks`: Read-only analytical query service for `GET /v1/locks/health` (acquisitions, contention events/rate, stale lock deletions, acquire exhaustion counts, conflict retries, and `lock_wait_ms`/`lock_hold_ms` distributions) across single-repo and all-repo scopes.
* `reviews`: Read-only analytical query service for `GET /v1/reviews/effectiveness` aggregating peer review findings, dispositions (`fixed`, `disputed`, `deferred`), first-pass approval rate, mean rework rounds, and `review_queue_wait_ms` distributions grouped by `(author_model, reviewer_model)`.
* `http`: Axum HTTP router and bearer-token authentication middleware implementing `/v1/health`, `/v1/ingest/*`, `/v1/fleet/agents`, `/v1/agents`, `/v1/agents/{agent}/activity`, `/v1/issues`, `/v1/issues/{issue_number}/timeline`, `/v1/kpis/summary`, `/v1/kpis/throughput`, `/v1/locks/health`, `/v1/reviews/effectiveness`, `/v1/baselines/commands`, `/v1/baselines/ci`, and `/v1/stream/events` per ADRs 0007, 0008, and 0018. All `/v1/*` handlers use private typed extractors (`ApiQuery`, `ApiPath`, `ApiJson`, and `ApiText`) instead of bare Axum `Query`/`Path`/`Json`/`String` extractors so every query, path, and body rejection returns `application/json` `ApiErrorResponse` (`invalid_query`, `invalid_path`, or `invalid_body` with preserved 4xx status codes).
* `ui`: Embedded web UI static asset and SPA fallback handler (`UiAssetSource`) enforcing immutable `/assets/*` caching, `no-cache` SPA fallback preserving percent-encoded `[bot]` and dotted routes, missing-asset / static-extension 404s, `/v1/*` JSON 404 isolation, and ADR 0008 security headers.
* `stream`: Lightweight in-process `TelemetryEventHub` broadcast channel and Server-Sent Events (SSE) stream engine supporting topic (`fleet`, `lifecycle`, `events`), `repo`, and `agent` filtering, race-free bounded `Last-Event-ID` replay, [snapshot recovery](#sse-reconnect-and-resync-semantics), and periodic `stream.heartbeat` keep-alives.
* `openapi`: Deterministic OpenAPI 3.1.0 specification builder (`utoipa`) covering the shipped `/v1/*` routes and SSE component schemas per ADR 0009.

## Private unit tests

The [HTTP](./src/http/tests.rs), [KPI](./src/kpis/tests.rs), [agent](./src/agents/tests.rs), [review](./src/reviews/tests.rs), [ingestion](./src/ingestion/tests.rs), [reconciliation](./src/reconciler/tests.rs) and [SSE](./src/stream/tests.rs) tests are private child modules of their respective services. They share the [in-memory telemetry store](./src/test_support.rs) and keep service-specific fixtures local.

## Ingest rejection diagnostics

`POST /v1/ingest/{events,metrics,ndjson}` returns `200 OK` with `accepted`, `duplicates` and `rejected` for processed batches, including partially rejected ones.
Each server instance writes a `telemetry.ingest_rejected` JSON warning to stderr on the first rejection per endpoint, then at most once every 60 seconds.
If the stderr write fails, the server still returns the original ingest response.
The next eligible rejection includes suppressed counts; idle endpoints do not flush. NDJSON lines count only under `ndjson`.
The `reasons` object contains only nonzero counts for `deserialization`, `unsupported_schema_version`, `empty_required_field`, `non_finite_value`, `payload_too_large` or `store_rejected` (unattributed storage rejections). Warnings never include record contents or parser errors.

## Work-level escalations

`GET /v1/fleet/agents`, agent activity `fleet_states` and SSE `fleet.updated` use the same `FleetAgentView`. For each `(repo, agent)`, `outstanding_escalation_count` counts distinct outstanding work items. The optional `escalation` selects the newest outstanding item, or the newest unknown or resolved item if none are outstanding. Equal trigger times prefer the lexically greatest `event_id`. No trigger means no summary and a zero count.

The summary reports `occurred_at`, `state`, known `resolved_at`, and the original issue, trace, PR, stage, `reason_code`, label, `assigned_to`, `diagnostic_comment` and `checks` when available. References contain identifiers, not diagnostic text or URLs. PR-only triggers stay PR-only. Current work, liveness, `last_error` and historical escalation metrics are independent.

Migration `0008` seeds the indexed `fleet_escalations` projection. Ingestion and reconciliation update affected work in the evidence transaction. Fleet reads do not replay history or call GitHub. Changes to the selected summary or count publish a fresh Fleet view even without another heartbeat, including when the resolving actor differs from the triggering agent. After a projection reconnect, reload the scoped REST snapshot.

Overlapping ingestion and reconciliation compare each agent's committed summary and count with the last Fleet view broadcast for that repository and agent, including heartbeat updates. Until the first broadcast, the comparison uses the pre-write snapshot. The hub serializes the final reads and broadcast, not GitHub requests.

After storage and projection succeed, a Fleet read failure does not change the ingest counts. The hub retries only the failed repository's snapshot once under the same lock, without repeating writes or advancing the comparison baseline. Each failed attempt logs a `telemetry.fleet_publish_failed` JSON warning with the operation, attempt and action, never identifiers, record contents or store errors.

`query_escalations(store, repo, agent)` reads one repository's `escalation.triggered` events without a rolling cutoff. It batches runner completion events, issue lifecycles and GitHub timeline evidence for the original work numbers. It needs no process cache or live GitHub requests. The optional agent filter applies to the latest trigger **after** reconstructing each history, not to the current assignee or the actor who resolved it.

`GET /v1/issues?escalation=outstanding` selects tracked issues whose latest episode is confirmed outstanding. The service reconstructs histories without an agent or time cutoff, then intersects their `(repo, issue_number)` keys with the usual lifecycle filters **before** cursor pagination. `agent` and `role` still select issue participants, and `from` and `to` still bound lifecycle recency. Neither `status=escalated` nor a nonzero historical escalation count is equivalent to this filter. PR-only records never supply issue keys. Omit `escalation` for the normal list without reconstruction; other values return `400`.

The key is the repository and original issue, or the original PR when no issue was recorded. A dual post contributes one item with both numbers. Triggers with neither number cannot identify work. Keep the original agent, stage, time, reason, label and optional assignee. Only use recorded check identifiers and a diagnostic comment whose target matches an original number and kind. Never infer a link from current work.

The active reconciler discovers PRs directly from persisted triggers, even without a heartbeat or tracked issue. It conditionally polls each original PR timeline until a merge is recorded, storing labels, removals, closures, reopenings, merges and submitted reviews under the PR number. Reviews appear on linked issue timelines but never establish a link or count as runner approvals. A PR closure does not close a linked issue. Human wait spans cover the union of blocking intervals on both threads.

Replay triggers and evidence by occurrence time, then by lexically ascending event ID, never by ingest sequence. Only evidence ordered **after** a trigger and **before** the next trigger can resolve that episode. At the recurrence timestamp, a completion or blocker removal with a smaller ID belongs to the previous episode; a larger ID belongs to the recurrence. Earlier labels still establish the initial blocker state. `outstanding_count()` counts only the latest **outstanding** episode of each item, not historical events.

Count each runner ID once and each GitHub ID once per entity. For identical times and IDs, replay runner events first, then lifecycle evidence, then GitHub events by original entity (issues before PRs, then by number). Lifecycle milestones use `lifecycle:closed`, `lifecycle:merged` and `lifecycle:unknown` as synthetic IDs. A matching close or merge already recorded for the issue at that time keeps its event ID rather than replaying a second time from the lifecycle.

GitHub snapshots are fallback evidence. When a native transition has the same repository, occurrence time and issue number for `snapshot:issue:<n>:closed` or PR number for `snapshot:pr:<n>:merged`, replay only the native transition at its own ID. An issue-scoped merge snapshot still links the issue to the PR's native merge, even if the trigger named only the issue. Without a match, replay the snapshot at its own ID. Both records remain stored.

* **Outstanding:** A timeline `labeled` event confirms an active `needs-human` or `needs-clarification` blocker on either original thread. The runner can apply the label before emitting the trigger.
* **Resolved:** After the trigger, a verified issue completion or closure, matching PR merge, or closure of PR-only work resolves it, even if labels remain. Use dated lifecycle milestones, runner or reconciled completion events, and GitHub close or merge events. Alternatively, require explicit removal of the reported blocker on every original target with no other confirmed blocker left. Keep the first verified resolution time. Closing an unmerged PR alone does not complete its issue.
* **Unknown:** Missing confirmation, incomplete removals, contradictory lifecycle evidence or a subsequent reopening without fresh completion are not proof of either state. A trigger or `escalated` lifecycle alone does not prove a label is active. Elapsed time, reassignment, offline agents, reconnects and missing comments are not transitions.

## SSE Reconnect and Resync Semantics

`GET /v1/stream/events` defaults to `fleet,lifecycle,events` when `topics` is omitted or empty. These dashboard topics support `Last-Event-ID` reconnection with bounded `telemetry.event` replay (`--stream-replay-window`, default `1,000`):

* **Initial watermark seeding and resync head advancement:** On initial connections without `Last-Event-ID` (and on `invalid_last_event_id` resync frames), `spawn_sse_stream` queries `TelemetryStore::latest_event_seq()` (`0` when empty) to seed the connection's sequence watermark so idle `stream.heartbeat` frames and `seq: None` reconciler `lifecycle.updated` / `fleet.updated` frames carry an accurate SSE `id:` without replaying pre-connect `telemetry.event` rows on subsequent reconnects. Likewise, `replay_window_exceeded` and `stream_lagged` resync frames query `TelemetryStore::latest_event_seq()` to advance the SSE `id:` watermark and `replay_cutoff_seq` monotonically to the persisted store head (falling back to `latest_seen` or the pre-lag watermark on store error) while preserving the client's original or pre-lag sequence in the JSON `last_event_id` payload.
* **`topics=events` only:** Replays missed persisted `telemetry.event` frames within the replay window without emitting `stream.resync_required`, suppressing duplicate live broadcasts at or below `replay_cutoff_seq`.
* **`fleet` or `lifecycle` subscribed (alone or combined with `events`):** Because `fleet.updated` and `lifecycle.updated` are live projection notifications (including `GitHubTimelineReconciler` updates carrying `seq: None` without a corresponding `telemetry_events` row), any valid `Last-Event-ID` reconnect within the replay window replays any subscribed `telemetry.event` frames up to `max_seq` and then emits `stream.resync_required` (`reason: "projection_topic_reconnect"`, `last_event_id: <after_seq>`, `id: <max_seq>`) so clients refresh their REST projections without silently missing state changes across short disconnects.
* **`fleet_publish_failed`:** If the retry also fails, matching Fleet subscribers must refresh their scoped REST snapshot. The hub scopes the signal to affected agents, or the whole repository if it cannot read the escalation changes. Other topics and repositories continue normally. The next successful watch republishes affected views even if they match the previous broadcast, because a REST refresh may have shown an intermediate state.
* **Canonical `stream.resync_required` reasons:** `invalid_last_event_id`, `replay_window_exceeded`, `replay_store_error`, `stream_lagged`, `projection_topic_reconnect`, and `fleet_publish_failed`.

### Private GitHub wakeups

The [standalone `wakeups` topic](../../docs/operations.md#private-repository-wakeups) carries only the [ADR 0024](../../docs/adrs/0024-github-app-webhooks.md) `GitHubWakeup` hint. Call `TelemetryEventHub::publish_wakeup` with the normalized hint **only after a new receipt commits**, never on duplicate or rollback. Publishing does not wait for subscribers or create a telemetry record.

Each subscribed repository has a bounded broadcast channel in the same process (default 1,024 entries), released when its last listener disconnects. A burst cannot evict dashboard events or cause another repository to lag. Connections start at the live tail, ignore `Last-Event-ID` and never consult the replay store. Neither `github.wakeup` nor the 15-second heartbeat carries a sequence or SSE `id`. On lag, `stream.resync_required` reports `stream_lagged` with `replay_window: 0`; refresh from GitHub rather than replaying hints.

## Analytical Query Strategy and Performance Revisit Trigger

Analytical query services in `fabrica-telemetry` compute aggregations in memory over time-bounded, event-name-filtered, and work-item-scoped reads (`TelemetryStore::list_events_by_names`, `TelemetryStore::list_events_for_work_items`, `TelemetryStore::get_issue_lifecycle`, `TelemetryStore::get_issue_lifecycles_batch`, `TelemetryStore::list_known_repos`, and related primitives) rather than pushing dialect-specific aggregation SQL down into both `fabrica-telemetry-sqlite` and `fabrica-telemetry-postgres`. This keeps `TelemetryStore` compact, avoids duplicating aggregation SQL across SQLite and PostgreSQL, and keeps domain math directly testable against in-memory contract doubles.

**Performance revisit trigger:** Migrate hot analytical aggregations from in-memory filtered reads to SQL pushdown if p95 analytical query latency becomes a bottleneck on large PostgreSQL deployments.
