---
title: fabrica-telemetry-sqlite
description: Implementation crate providing the SQLite (WAL) TelemetryStore adapter and embedded forward-only schema migrations
author: Tim Park
ms.date: 2026-12-11
ms.topic: reference
keywords:
  - rust
  - implementation
  - telemetry
  - sqlite
  - wal
  - migrations
estimated_reading_time: 1
---

## Overview

* **Crate kind:** Implementation (library only)
* **Workspace dependencies:** `fabrica-core`

`fabrica-telemetry-sqlite` implements `fabrica_core::TelemetryStore` backed by embedded SQLite (`journal_mode=WAL`, `synchronous=NORMAL`, `busy_timeout=5000`, `foreign_keys=ON`) per ADR 0007 and ADR 0008:

* `migrations`: Forward-only versioned SQL migrations (`migrations/NNNN_*.sql`) tracked in `schema_migrations`.
  * Migration `0015` stores optional runner revision evidence in `agent_fleet_state.revision_json`. Existing rows have no evidence until a new runner reports it.
  * Migration `0018` indexes merge candidates and trace- and PR-linked Copilot calls for [delivery costs](../fabrica-telemetry/README.md#delivery-costs). A single read transaction batches selected keys with `json_each` for bounded invocation and stage visit reads.
  * [Original requirement costs](../fabrica-telemetry/README.md#original-requirement-costs) use the same indexes and a single snapshot to expand split membership, including earlier merges and planning traces without PRs.
* `activity_spend`: Reads [period charges](../fabrica-telemetry/README.md#activity-spend) and their repository-scoped lifecycle, merge and timeline evidence in one read transaction using bounded `json_each` key batches.
* [ADR 0024](../../docs/adrs/0024-github-app-webhooks.md): Migration `0011` adds `github_webhook_deliveries`. A single insert commits the `(app_id, delivery_id)` key, receipt time and normalized `WebhookReceipt` JSON, never the raw request. Indexed pending reads use fixed-width UTC times. Completion clears the JSON atomically; only keys and timing/attempt metadata remain until the completion-based retention cutoff. Pending work never expires.
* `escalations`: Migration `0008` backfills one row per escalated work item. Migration `0010` refreshes summaries from versions 8 and 9 once using corrected event ordering and GitHub completion deduplication. Transactional updates and indexed rank/count queries supply [Fleet summaries](../fabrica-telemetry/README.md#work-level-escalations) without scanning historical events on refresh.
  * `page_fleet_escalations` reads full-scope counts and a bounded page of outstanding summaries from the same projection snapshot.
* `topology`: ADR 0017 atomic replacement of stage executions, transitions, loop cycles, and optional lifecycle summaries. Migration `0006` indexes workflow-run events and seeds `workflow_units` for incremental backfill. A nullable tracking flag distinguishes pending units from completed projections with no rows. Scoped reads select recent units before loading their matching rows in one read transaction.
  * Historical writes update only pending keys and compare the stored lifecycle under the SQLite write lock. A live replacement, deletion or revised lifecycle prevents a stale replay from committing.
  * Migration `0019` indexes missing rework splits and records unrecoverable attempts. The bounded page combines repairs and pending topology keys before replay.
* `store`: `SqliteTelemetryStore` with idempotent event/metric/timeline ingestion, fleet state and `issue_participants` projections, single-repo and all-repo analytical queries, cursor-paginated feeds, and monotonic `seq`-ordered SSE replay.
  * Migration `0012` marks provisional timeline transitions and indexes pending repairs by repository, thread and occurrence time. Existing rows remain confirmed. `apply_github_timeline` retires covered rows, upserts REST observations and refreshes Fleet escalations in one transaction.
  * Migration `0013` seeds `github_timeline_repairs` from provisional threads. Each new provisional write queues its thread in the same transaction. The key survives replacement of those facts until the reconciler finishes rebuilding lifecycles.
  * Migration `0014` stores the pinned REST lookback and last completed sweep per repository in `github_sweeps`, independent of receipt retention.
  * Migration `0016` backfills `merge_ci` from feature delivery merge events and merged issue lifecycles. Both write paths queue subsequent merges transactionally. A newer read replaces the JSON evidence and retry schedule together, once per repository and PR.
  * Migration `0020` indexes verified deliveries for [regression reconciliation](../../docs/operations.md#maintainer-confirmed-regressions). Only a newer read matching the current delivery can replace its evidence and schedule.
  * Migration `0021` stores the [reversal scan](../../docs/operations.md#seven-day-default-branch-reversals), evidence and independent retry schedule on each verified delivery.
  * Migration `0022` indexes merge SHAs and joins `delivery_completions` to [quality evidence](../../docs/operations.md#post-merge-quality), the exact CI parent and the first linked implementation invocation in one bounded read.
  * Migration `0017` indexes verified GitHub snapshots and backfills execution boundaries from delivery events. `active` reads [active throughput](../../docs/operations.md#active-throughput) candidates and overlapping execution in one read transaction with a shared row budget.
  * `list_pr_issue_candidates` combines runner and verified GitHub links, including issues not yet materialized. The issue timeline joins PR reviews and transitions but shows only the issue copy of a merge snapshot, not its retained PR source.
  * `list_events_for_work_items` pairs each PR, issue trace, or issue lookup with its repository. Migration `0009` adds partial PR and issue indexes alongside the existing trace index.
  * `list_github_work_events` uses `json_each` to batch original issue and PR numbers in one repository, including PR merges recorded on issue timelines, for [work-level escalations](../fabrica-telemetry/README.md#work-level-escalations).
  * `list_issue_lifecycles_scoped` binds outstanding `(repo, issue_number)` pairs as one JSON array to filter before pagination without a parameter per issue.
  * [Issue pagination](../fabrica-telemetry/README.md#issue-pagination) converts the shared cursor timestamp back to fixed-width UTC text for the indexed nanosecond comparison.
