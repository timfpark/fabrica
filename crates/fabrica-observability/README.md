---
title: fabrica-observability
description: Implementation crate providing redacted NDJSON/pretty structured logging, host profiling, and pluggable metrics sinks
author: Tim Park
ms.date: 2026-12-12
ms.topic: reference
keywords:
  - rust
  - implementation
  - observability
  - logging
  - metrics
  - telemetry
estimated_reading_time: 1
---

## Overview

* **Crate kind:** Implementation (library only)
* **Workspace dependencies:** `fabrica-core`

`fabrica-observability` owns Fabrica's logging, host profiling, metrics export, HTTP telemetry shipping, and live runner heartbeats per ADRs 0003 and 0007:

* `logger`: Four-layer redacting NDJSON (`stderr`) and pretty structured logger with `LogLevel` filtering and injectable writers.
* `host`: Execution-environment `HostProfile` detection (`os`, `arch`, `cpu_count`, `containerized`).
* `metrics`: Pluggable `MetricsSinkPort` implementations (`none`, `jsonl`, and `otlp` HTTP via `rustls`).
* `shipper`: Non-blocking batched HTTP telemetry exporter (`TelemetryShipper`) with bounded event/metric buffers, optional bounded per-`(repo, agent)` on-shutdown NDJSON disk spooling and startup replay, and fan-out adapters (`FanoutTelemetrySink`, `FanoutMetricsSink`) posting to `fabrica-telemetry-api`.
* `heartbeat`: Periodic background runner liveness reporter (`HeartbeatReporter`) emitting `runner.heartbeat` events with current stage, issue, PR state, and dynamically refreshed runtime configuration (`polling_interval_seconds` and CONWIP cap `max_active_backlog_items`), including immediate `info` heartbeats when `max_active_backlog_items` changes.

## Telemetry spool lifecycle and failure isolation

Successful ingest responses never trigger a retry. When a `2xx` response reports rejected items, the shipper emits a rate-limited `telemetry.ship_dropped` warning to `stderr` with `reason: "partial_batch_rejected"`, `endpoint`, `http_status`, and the total `rejected` for that endpoint since its last warning. Empty or unreadable success bodies do not generate warnings.

When `TelemetryShipperConfig::spool_dir` is set (wired by default in `fabrica-runner` via `FABRICA_TELEMETRY_SPOOL_DIR` > `$XDG_STATE_HOME/fabrica/telemetry-spool` > `$HOME/.local/state/fabrica/telemetry-spool` > temp dir), `TelemetryShipper` preserves unsent redacted telemetry across runner restarts during temporary `fabrica-telemetry-api` outages:

* **Per-`(repo, agent)` isolation:** Spool files are named `<sanitized-repo>--<sanitized-agent>-<hash>.events.ndjson` and `.metrics.ndjson` inside `spool_dir` (`spool_file_stem`), avoiding path traversal and cross-agent contention under `fabrica-runner`'s exclusive same-host `(repo, agent)` instance lock.
* **Shutdown persistence & bounded temp-file slot:** After `shutdown_and_flush()` finishes its bounded final HTTP flush (restoring any timed-out in-flight batch back into memory), remaining already-redacted records are written atomically via a single deterministic same-directory mode-`0600` temp slot (`.<name>.tmp`) + `fsync` + `rename` within a bounded I/O budget (`spool_io_timeout`, default 2s). Stale regular `.tmp` / `.tmp.*` files belonging exclusively to the pair are safely reclaimed on startup and write so interrupted shutdowns never accumulate unbounded disk usage or cause `AlreadyExists` collisions across container restarts.
* **Strict bounds & milestone priority:** Entry counts are bounded by `buffer_capacity` and file sizes by `spool_max_bytes` (default 4 MiB per file), evicting the oldest non-milestone events first so milestone events survive prolonged or back-to-back outages.
* **Startup replay, chronological merge & generation isolation:** `TelemetryShipper::start()` never performs synchronous filesystem I/O on the caller thread; the background worker loads spooled records within `spool_io_timeout`, rejecting non-regular files (such as FIFOs, symlinks, or directories) via `symlink_metadata` without blocking. Valid lines are re-redacted and merged chronologically ahead of any already-buffered live records using the normal bounded `push` overflow policy (so newer live records supersede stale spooled records at capacity while preserving milestone priority and accurate replay counts), then flushed immediately (relying on ADR 0007 server-side `event_id` idempotency). Once read completely to EOF, the loaded generation is atomically isolated into a single deterministic pair-scoped `.replaying` slot so a stalled asynchronous post-delivery cleanup thread can never delete a newer generation persisted to the primary spool path on shutdown while keeping aggregate on-disk storage strictly bounded (at most primary + one replay slot per endpoint) even if file removals fail repeatedly across restarts; interrupted `.replaying` and legacy `.replaying.*` files are recovered or reclaimed on the next startup with cleanup failures reported via `spool_remove_error`. On directory enumeration failures (`spool_list_error`), read/isolation errors, non-regular inputs, or timeouts, startup marks the spool `PreservedIncomplete` and leaves unread files on disk untouched so records are never lost.
* **Failure isolation:** Corrupt or truncated lines are skipped with a single `telemetry.ship_dropped` stderr warning; any filesystem error or storage stall (unwritable path, read-only container, full disk, stalled mount) logs a redacted warning and degrades gracefully to in-memory drop behavior without ever failing startup or blocking the runner.
