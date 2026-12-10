---
title: fabrica-observability
description: Implementation crate providing redacted NDJSON/pretty structured logging, host profiling, and pluggable metrics sinks
author: Tim Park
ms.date: 2026-12-10
ms.topic: reference
keywords:
  - rust
  - implementation
  - observability
  - logging
  - metrics
estimated_reading_time: 1
---

## Overview

* **Crate kind:** Implementation (library only)
* **Workspace dependencies:** `fabrica-core`

`fabrica-observability` owns Fabrica's logging, host profiling, and metrics export side effects per ADR 0003:

* `logger`: Four-layer redacting NDJSON (`stderr`) and pretty structured logger with `LogLevel` filtering and injectable writers.
* `host`: Execution-environment `HostProfile` detection (`os`, `arch`, `cpu_count`, `containerized`).
* `metrics`: Pluggable `MetricsSinkPort` implementations (`none`, `jsonl`, and `otlp` HTTP via `rustls`).
