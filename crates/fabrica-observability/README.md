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
* `shipper`: Non-blocking batched HTTP telemetry exporter (`TelemetryShipper`) with bounded event/metric buffers and fan-out adapters (`FanoutTelemetrySink`, `FanoutMetricsSink`) posting to `fabrica-telemetry-api`.
* `heartbeat`: Periodic background runner liveness reporter (`HeartbeatReporter`) emitting `runner.heartbeat` events with current stage, issue, PR state, and dynamically refreshed runtime configuration (`polling_interval_seconds` and CONWIP cap `max_active_backlog_items`), including immediate `info` heartbeats when `max_active_backlog_items` changes.
