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
* `issues`: Read-only query service for `GET /v1/issues` (single-repo, all-repo, status, agent/role slicing, time-range, and cursor pagination) and `GET /v1/issues/{issue_number}/timeline` (joining runner events, GitHub milestones, `decompose_issue_timeline` phase spans, and per-`(stage, model)` breakdowns).
* `kpis`: Read-only analytical query service for `GET /v1/kpis/summary` (merge throughput, human-merged PRs, lead/cycle time distributions, 7-bucket phase breakdown plus orthogonal `rework_ms`, escalations by reason, AI spend per merge, active CONWIP, and backlog anomaly counts) across single-repo, all-repo, and per-agent slices.
* `locks`: Read-only analytical query service for `GET /v1/locks/health` (acquisitions, contention events/rate, stale lock deletions, acquire exhaustion counts, conflict retries, and `lock_wait_ms`/`lock_hold_ms` distributions) across single-repo and all-repo scopes.
* `reviews`: Read-only analytical query service for `GET /v1/reviews/effectiveness` aggregating peer review findings, dispositions (`fixed`, `disputed`, `deferred`), first-pass approval rate, mean rework rounds, and `review_queue_wait_ms` distributions grouped by `(author_model, reviewer_model)`.
* `http`: Axum HTTP router and bearer-token authentication middleware implementing `/v1/health`, `/v1/ingest/*`, `/v1/fleet/agents`, `/v1/agents`, `/v1/agents/{agent}/activity`, `/v1/issues`, `/v1/issues/{issue_number}/timeline`, `/v1/kpis/summary`, `/v1/locks/health`, `/v1/reviews/effectiveness`, `/v1/baselines/commands`, `/v1/baselines/ci`, and `/v1/stream/events` per ADRs 0007 and 0008.
* `ui`: Embedded web UI static asset and SPA fallback handler (`UiAssetSource`) enforcing immutable `/assets/*` caching, `no-cache` SPA fallback preserving percent-encoded `[bot]` and dotted routes, missing-asset / static-extension 404s, `/v1/*` JSON 404 isolation, and ADR 0008 security headers.
* `stream`: Lightweight in-process `TelemetryEventHub` broadcast channel and Server-Sent Events (SSE) stream engine supporting topic (`fleet`, `lifecycle`, `events`), `repo`, and `agent` filtering, race-free bounded `Last-Event-ID` replay (`stream.resync_required` on overflow or lag), and periodic `stream.heartbeat` keep-alives.
* `openapi`: Deterministic OpenAPI 3.1.0 specification builder (`utoipa`) covering the shipped `/v1/*` routes and SSE component schemas per ADR 0009.

## Analytical Query Strategy and Performance Revisit Trigger

Analytical query services in `fabrica-telemetry` compute aggregations in memory over time-bounded, event-name-filtered reads (`TelemetryStore::list_events_by_names`, `TelemetryStore::get_issue_lifecycle`, `TelemetryStore::list_known_repos`, and related primitives) rather than pushing dialect-specific aggregation SQL down into both `fabrica-telemetry-sqlite` and `fabrica-telemetry-postgres`. This keeps `TelemetryStore` compact, avoids duplicating aggregation SQL across SQLite and PostgreSQL, and keeps domain math directly testable against in-memory contract doubles.

**Performance revisit trigger:** Migrate hot analytical aggregations from in-memory filtered reads to SQL pushdown if p95 analytical query latency becomes a bottleneck on large PostgreSQL deployments.
