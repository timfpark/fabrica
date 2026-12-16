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
* `fleet`: Deterministic `agent_fleet_state` snapshot projection from `runner.heartbeat` and `runner.stopped` events plus query-time liveness classification (`active`, `idle`, `stale`, `offline`, `unmonitored`) with optional `repo` and `agent` filtering.
* `agents`: Cross-repo and single-repo agent analytical query service (`GET /v1/agents` roster and `GET /v1/agents/{agent}/activity` drill-down with rolled-up liveness, per-repo and aggregate metrics, participated issues joined with `issue_lifecycles`, and cursor-paginated event feeds).
* `baselines`: Deterministic `execution_baselines` projection from `command.completed`, `ci.check.completed`, and `ci.run.completed` events plus rolling command and CI baseline queries.
* `reconciler`: Read-only background `GitHubTimelineReconciler` programmed against `TelemetryStore` and `GitHubTimelineClient` (default 60s active/handoff poll, 300s sweep) supporting explicit repository allowlists or dynamic telemetry-driven discovery, deduplicating milestones into `github_timeline_events`, emitting synthetic `pr.merged_reconciled` / `issue.completed_reconciled` close-out events for Stage 6 human-merged PRs, and materializing `issue_lifecycles` via `fabrica-core`'s wall-clock phase-decomposition calculator.
* `issues`: Read-only query service for `GET /v1/issues` (single-repo, all-repo, single or comma-separated multi-status filtering, agent/role slicing, time-range, and cursor pagination) and `GET /v1/issues/{issue_number}/timeline` (joining runner events, GitHub milestones, `decompose_issue_timeline` phase spans, transitions, loop cycles, and per-`(stage, model)` breakdowns).
* `test_support`: Test-only `InMemoryTelemetryStore` reference implementation of ADR 0017 atomic unit replacement, indexed workflow-run events, bounded backfill discovery, and scoped projection queries. The `test-support` feature exports the store for binary-hosted conformance tests.
* `kpis`: Read-only analytical query service for `GET /v1/kpis/summary` (merge throughput, human-merged PRs from handoffs/reconciled events/non-bot `merged_by` while excluding autonomous merges without `handoff_at` that have a runner-emitted `pr.merged` event or case-insensitive `merged_by == owner_agent` match for `GH_TOKEN` machine-user pools, lead/cycle time distributions, 7-bucket phase breakdown plus orthogonal `rework_ms` and additive Option A `first_pass_*`/`rework_*` sub-totals per ADR 0018 §3.3 with pre-migration fallback—zeroing unattributable `rework_ms` when raw events are missing/pruned so `first_pass_* == raw_*` and Option A's 8 buckets sum to 100% of Lead Time without double-counting, sampled over merged issues with reconciled post-claim telemetry to prevent zero-dilution, live cumulative `active_work` agent execution and human wait across in-flight/escalated lifecycles, escalations by reason, AI spend per merge, active CONWIP, repository-scoped live `conwip_capacity` rollups per ADR 0018 §3.1, and backlog anomaly counts) and `GET /v1/kpis/throughput` (server-side UTC time-bucketed `hour`/`day`/`week` autonomous vs. human-merged PR throughput series with deterministic default bucketing, contiguous zero-filling, `is_partial` boundary flags, `366`-bucket ceiling validation, and exact elapsed-window rates per ADR 0018 §3.2) across single-repo, all-repo, per-agent, and per-workflow slices.
* `locks`: Read-only analytical query service for `GET /v1/locks/health` (acquisitions, contention events/rate, stale lock deletions, acquire exhaustion counts, conflict retries, and `lock_wait_ms`/`lock_hold_ms` distributions) across single-repo and all-repo scopes.
* `reviews`: Read-only analytical query service for `GET /v1/reviews/effectiveness` aggregating peer review findings, dispositions (`fixed`, `disputed`, `deferred`), first-pass approval rate, mean rework rounds, and `review_queue_wait_ms` distributions grouped by `(author_model, reviewer_model)`.
* `http`: Axum HTTP router and bearer-token authentication middleware implementing `/v1/health`, `/v1/ingest/*`, `/v1/fleet/agents`, `/v1/agents`, `/v1/agents/{agent}/activity`, `/v1/issues`, `/v1/issues/{issue_number}/timeline`, `/v1/kpis/summary`, `/v1/kpis/throughput`, `/v1/locks/health`, `/v1/reviews/effectiveness`, `/v1/baselines/commands`, `/v1/baselines/ci`, and `/v1/stream/events` per ADRs 0007, 0008, and 0018. All `/v1/*` handlers use private typed extractors (`ApiQuery`, `ApiPath`, `ApiJson`, and `ApiText`) instead of bare Axum `Query`/`Path`/`Json`/`String` extractors so every query, path, and body rejection returns `application/json` `ApiErrorResponse` (`invalid_query`, `invalid_path`, or `invalid_body` with preserved 4xx status codes).
* `ui`: Embedded web UI static asset and SPA fallback handler (`UiAssetSource`) enforcing immutable `/assets/*` caching, `no-cache` SPA fallback preserving percent-encoded `[bot]` and dotted routes, missing-asset / static-extension 404s, `/v1/*` JSON 404 isolation, and ADR 0008 security headers.
* `stream`: Lightweight in-process `TelemetryEventHub` broadcast channel and Server-Sent Events (SSE) stream engine supporting topic (`fleet`, `lifecycle`, `events`), `repo`, and `agent` filtering, race-free bounded `Last-Event-ID` replay, deterministic `stream.resync_required` emission (`invalid_last_event_id`, `replay_window_exceeded`, `replay_store_error`, `stream_lagged`, and `projection_topic_reconnect` whenever `fleet` or `lifecycle` is subscribed on `Last-Event-ID` reconnect), and periodic `stream.heartbeat` keep-alives.
* `openapi`: Deterministic OpenAPI 3.1.0 specification builder (`utoipa`) covering the shipped `/v1/*` routes and SSE component schemas per ADR 0009.

## SSE Reconnect and Resync Semantics

`GET /v1/stream/events` supports `Last-Event-ID` reconnection with bounded `telemetry.event` replay (`--stream-replay-window`, default `1,000`):

* **Initial watermark seeding and resync head advancement:** On initial connections without `Last-Event-ID` (and on `invalid_last_event_id` resync frames), `spawn_sse_stream` queries `TelemetryStore::latest_event_seq()` (`0` when empty) to seed the connection's sequence watermark so idle `stream.heartbeat` frames and `seq: None` reconciler `lifecycle.updated` / `fleet.updated` frames carry an accurate SSE `id:` without replaying pre-connect `telemetry.event` rows on subsequent reconnects. Likewise, `replay_window_exceeded` and `stream_lagged` resync frames query `TelemetryStore::latest_event_seq()` to advance the SSE `id:` watermark and `replay_cutoff_seq` monotonically to the persisted store head (falling back to `latest_seen` or the pre-lag watermark on store error) while preserving the client's original or pre-lag sequence in the JSON `last_event_id` payload.
* **`topics=events` only:** Replays missed persisted `telemetry.event` frames within the replay window without emitting `stream.resync_required`, suppressing duplicate live broadcasts at or below `replay_cutoff_seq`.
* **`fleet` or `lifecycle` subscribed (alone or combined with `events`):** Because `fleet.updated` and `lifecycle.updated` are live projection notifications (including `GitHubTimelineReconciler` updates carrying `seq: None` without a corresponding `telemetry_events` row), any valid `Last-Event-ID` reconnect within the replay window replays any subscribed `telemetry.event` frames up to `max_seq` and then emits `stream.resync_required` (`reason: "projection_topic_reconnect"`, `last_event_id: <after_seq>`, `id: <max_seq>`) so clients refresh their REST projections without silently missing state changes across short disconnects.
* **Canonical `stream.resync_required` reasons:** `invalid_last_event_id`, `replay_window_exceeded`, `replay_store_error`, `stream_lagged`, and `projection_topic_reconnect`.

## Analytical Query Strategy and Performance Revisit Trigger

Analytical query services in `fabrica-telemetry` compute aggregations in memory over time-bounded, event-name-filtered, and work-item-scoped reads (`TelemetryStore::list_events_by_names`, `TelemetryStore::list_events_for_work_items`, `TelemetryStore::get_issue_lifecycle`, `TelemetryStore::get_issue_lifecycles_batch`, `TelemetryStore::list_known_repos`, and related primitives) rather than pushing dialect-specific aggregation SQL down into both `fabrica-telemetry-sqlite` and `fabrica-telemetry-postgres`. This keeps `TelemetryStore` compact, avoids duplicating aggregation SQL across SQLite and PostgreSQL, and keeps domain math directly testable against in-memory contract doubles.

**Performance revisit trigger:** Migrate hot analytical aggregations from in-memory filtered reads to SQL pushdown if p95 analytical query latency becomes a bottleneck on large PostgreSQL deployments.
