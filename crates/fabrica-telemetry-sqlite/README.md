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

* `migrations`: Forward-only versioned SQL migrations (`migrations/0001_init.sql`) tracked in `schema_migrations`.
* `store`: `SqliteTelemetryStore` with idempotent event/metric/timeline ingestion, fleet state and `issue_participants` projections, single-repo and all-repo analytical queries, cursor-paginated feeds, and monotonic `seq`-ordered SSE replay.
