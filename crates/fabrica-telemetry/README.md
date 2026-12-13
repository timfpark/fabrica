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
* `baselines`: Deterministic `execution_baselines` projection from `command.completed`, `ci.check.completed`, and `ci.run.completed` events plus rolling command and CI baseline queries.
* `reconciler`: Read-only background `GitHubTimelineReconciler` programmed against `TelemetryStore` and `GitHubTimelineClient` (default 60s active/handoff poll, 300s sweep) that deduplicates milestones into `github_timeline_events`, emits synthetic `pr.merged_reconciled` / `issue.completed_reconciled` close-out events for Stage 6 human-merged PRs, and materializes `issue_lifecycles` via `fabrica-core`'s wall-clock phase-decomposition calculator.
