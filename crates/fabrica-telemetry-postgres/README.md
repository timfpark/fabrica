---
title: fabrica-telemetry-postgres
description: Implementation crate providing the PostgreSQL 16+ TelemetryStore adapter, forward-only embedded migrations, and commit-safe SSE seq watermark
author: Tim Park
ms.date: 2026-12-11
ms.topic: reference
keywords:
  - rust
  - implementation
  - telemetry
  - postgres
  - storage
estimated_reading_time: 2
---

## Overview

* **Crate kind:** Implementation (library only)
* **Workspace dependencies:** `fabrica-core`

`fabrica-telemetry-postgres` owns Fabrica's optional PostgreSQL 16+ implementation of `fabrica-core::TelemetryStore` per [ADR 0007](../../docs/adrs/0007-telemetry-database-state-ledger-and-outbox.md) using pure-Rust TLS (`rustls` via `sqlx`):

* `migrations`: Embedded forward-only versioned SQL migrations (`migrations/NNNN_*.sql`) tracked in `schema_migrations(version, applied_at)`.
  * Migration `0015` stores optional runner revision evidence in `agent_fleet_state.revision_json`. Existing rows have no evidence until a new runner reports it.
  * Migration `0018` indexes merge candidates and trace- and PR-linked Copilot calls for [delivery costs](../fabrica-telemetry/README.md#delivery-costs). A repeatable-read transaction batches selected keys for bounded invocation and stage visit reads.
  * [Original requirement costs](../fabrica-telemetry/README.md#original-requirement-costs) use the same indexes and a read-only repeatable-read snapshot to expand split membership, including earlier merges and planning traces without PRs.
* `activity_spend`: Reads [period charges](../fabrica-telemetry/README.md#activity-spend) and their repository-scoped lifecycle, merge and timeline evidence in one repeatable-read transaction using bounded JSONB key batches.
* [ADR 0024](../../docs/adrs/0024-github-app-webhooks.md): Migration `0011` adds `github_webhook_deliveries`. A single insert commits the `(app_id, delivery_id)` key, receipt time and normalized `WebhookReceipt` JSONB, never the raw request. Pending reads and completion-based retention use separate partial indexes. Completion atomically clears the JSONB, retaining only keys and timing/attempt metadata. Pending work never expires. Use microsecond precision for `TIMESTAMPTZ` attempt and retention boundaries.
* `escalations`: Migration `0008` backfills one row per escalated work item. Migration `0010` refreshes summaries from versions 8 and 9 once using corrected event ordering and GitHub completion deduplication. Repository-scoped transaction advisory locks serialize trigger and evidence updates. Indexed rank/count queries supply [Fleet summaries](../fabrica-telemetry/README.md#work-level-escalations) without replaying history.
  * `page_fleet_escalations` reads full-scope counts and a bounded page of outstanding summaries from the same projection snapshot.
* `watermark`: Commit-safe `seq` watermark via transaction-scoped PostgreSQL advisory locking (`INGEST_SEQ_ADVISORY_LOCK_KEY` / `acquire_ingest_seq_lock`), serializing `telemetry_events.seq` assignment until commit so SSE `Last-Event-ID` consumers can never permanently skip events across concurrent or multi-row transactions.
* `projection`: Pure projection helpers mapping ingested `LogRecord` events into `agent_fleet_state`, `issue_participants`, and `execution_baselines`.
* `topology`: ADR 0017 per-unit locking and atomic replacement of stage executions, transitions, loop cycles, and optional lifecycle summaries. Migration `0006` indexes workflow-run events and seeds `workflow_units` for incremental backfill. A nullable tracking flag distinguishes pending units from completed projections with no rows. Scoped reads return metadata and bounded unit projections in one snapshot.
  * Historical writes update only pending keys and compare the stored lifecycle under the repository advisory lock. A live replacement, deletion or revised lifecycle prevents a stale replay from committing.
  * Migration `0019` indexes missing rework splits and records unrecoverable attempts. The bounded page combines repairs and pending topology keys before replay.
* `query`: Event cursor encoding/decoding and multi-repo / per-agent SQL query builders. [Issue pagination](../fabrica-telemetry/README.md#issue-pagination) uses the shared core codec with the stored `TIMESTAMPTZ` key at microsecond precision.
* `store`: `PostgresTelemetryStore` implementing `fabrica_core::TelemetryStore`.
  * Migration `0012` marks provisional timeline transitions and indexes pending repairs by repository, thread and occurrence time. Existing rows remain confirmed. `apply_github_timeline` retires covered rows, upserts REST observations and refreshes Fleet escalations under the same repository lock and transaction.
  * Migration `0013` seeds `github_timeline_repairs` from provisional threads. Each new provisional write queues its thread in the same transaction. The key survives replacement of those facts until the reconciler finishes rebuilding lifecycles.
  * Migration `0014` stores the pinned REST lookback and last completed sweep per repository in `github_sweeps`, independent of receipt retention.
  * Migration `0016` backfills `merge_ci` from feature delivery merge events and merged issue lifecycles. Both write paths queue subsequent merges transactionally. A newer read replaces the JSONB evidence and retry schedule together, once per repository and PR.
  * Migration `0020` indexes verified deliveries for [regression reconciliation](../../docs/operations.md#maintainer-confirmed-regressions). Only a newer read matching the current delivery can replace its evidence and schedule.
  * Migration `0021` stores the [reversal scan](../../docs/operations.md#seven-day-default-branch-reversals), evidence and independent retry schedule on each verified delivery.
  * Migration `0022` indexes merge SHAs and joins `delivery_completions` to [quality evidence](../../docs/operations.md#post-merge-quality), the exact CI parent and the first linked implementation invocation in one bounded read.
  * Migration `0017` indexes verified GitHub snapshots and backfills execution boundaries from delivery events. `active` reads [active throughput](../../docs/operations.md#active-throughput) candidates and overlapping execution in one repeatable-read transaction with a shared row budget.
  * `list_pr_issue_candidates` combines runner and verified GitHub links, including issues not yet materialized. The issue timeline joins PR reviews and transitions but shows only the issue copy of a merge snapshot, not its retained PR source.
  * `list_events_for_work_items` pairs each PR, issue trace, or issue lookup with its repository. Migration `0009` adds partial PR and issue indexes alongside the existing trace index.
  * `list_github_work_events` binds an array of original issue and PR numbers in one repository, including PR merges recorded on issue timelines, for [work-level escalations](../fabrica-telemetry/README.md#work-level-escalations).
  * `list_issue_lifecycles_scoped` pairs repository and issue number arrays with `UNNEST` to select outstanding issue keys before pagination.

## Running PostgreSQL integration tests

Unit tests (migration SQL validation, projections, cursor encoding, and query construction) always run via `cargo test -p fabrica-telemetry-postgres`.

Live PostgreSQL integration tests in `tests/postgres_integration.rs` are automatically enabled when `FABRICA_TEST_POSTGRES_URL` is set in the environment (and skip cleanly with an informational message when unset):

```bash
export FABRICA_TEST_POSTGRES_URL="postgres://postgres:postgres@127.0.0.1:5432/fabrica_test"
cargo test -p fabrica-telemetry-postgres --test postgres_integration -- --nocapture
```

Each integration test creates an isolated temporary PostgreSQL schema (`fabrica_test_<uuid>`), runs embedded migrations inside that schema, exercises all `TelemetryStore` operations (including multi-repo/per-agent queries, `issue_participants`, and concurrent out-of-order `seq` watermark visibility), and drops the temporary schema on completion.
