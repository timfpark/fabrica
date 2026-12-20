---
title: fabrica-telemetry-api
description: Binary crate providing the fabrica-telemetry-api HTTP server, storage wiring, reconciler composition, healthcheck, and OpenAPI generator
author: Tim Park
ms.date: 2026-12-12
ms.topic: reference
keywords:
  - rust
  - binary
  - telemetry
  - api
  - openapi
estimated_reading_time: 1
---

## Overview

* **Crate kind:** Binary (binary only — exposes no library target)
* **Workspace dependencies:** `fabrica-core`, `fabrica-github`, `fabrica-telemetry`, `fabrica-telemetry-sqlite`, `fabrica-telemetry-postgres`

`fabrica-telemetry-api` is the thin composition root for Fabrica's observability service per [ADR 0007](../../docs/adrs/0007-telemetry-database-state-ledger-and-outbox.md), [ADR 0008](../../docs/adrs/0008-observability-web-ui-and-dashboard.md), and [ADR 0009](../../docs/adrs/0009-webapp-implementation-architecture.md):

* Selects and initializes `fabrica-telemetry-sqlite` (default) or `fabrica-telemetry-postgres` (`postgres://` / `postgresql://`) from `FABRICA_TELEMETRY_DATABASE_URL`, supporting `--migrate-only` and `--no-migrate`.
* Embeds `webapp/dist/` at compile time behind the default `embed-ui` Cargo feature (`rust-embed` with `debug-embed` + `build.rs` missing-asset guard), supports headless builds via `--no-default-features`, and supports runtime UI opt-out via `--no-ui` or `FABRICA_TELEMETRY_UI_ENABLED=false`.
* Enforces `127.0.0.1:8080` default bind and ADR 0007 / ADR 0008 bearer-token authentication rules (`FABRICA_TELEMETRY_INGEST_TOKEN`, `FABRICA_TELEMETRY_READ_TOKEN`, `--allow-insecure-no-auth`).
* Wires `HttpGitHubTimelineClient` and `GitHubTimelineReconciler` when read-only GitHub credentials are configured, tracking either `FABRICA_TELEMETRY_REPOS` / `--repos` or dynamically discovered repositories from telemetry state, and shares a `TelemetryEventHub` between ingestion, reconciliation, and `GET /v1/stream/events` SSE subscribers (configurable via `--stream-replay-window` and `--stream-heartbeat-interval-ms`).
* Serves [private repository wakeups](../../docs/operations.md#private-repository-wakeups) on the same SSE route only with an explicit read token. These live hints do not participate in dashboard replay.
* [Explicit webhook configuration](../../docs/cli.md#telemetry-api-webhook-configuration) connects one shared App's HMAC receiver to the selected durable store, the live hub and the reconciler's worker. By default or with `--webhook-paused`, `POST /v1/webhooks/github` returns `404`. Partial receiver settings or unavailable local recovery credentials fail startup. The reconciler drains pending receipts on startup, after commit and on active ticks. See [private diagnostics and rollback](../../docs/operations.md#optional-shared-app-webhook).
* On Ctrl+C or Unix `SIGTERM`, stops accepting requests, closes SSE streams and cancels reconciliation. HTTP draining and background cleanup share a five-second deadline. A second signal or an expired deadline forces exit with status `1` and a reason on stderr.
* Exposes `fabrica-telemetry-api healthcheck` for exec-form container health checks and `fabrica-telemetry-api openapi` to emit the deterministic OpenAPI 3.1.0 specification committed at `crates/fabrica-telemetry-api/openapi.json`.
* Serves [scoped escalation summaries](../fabrica-telemetry/README.md#work-level-escalations) and [runner revision evidence](../../docs/operations.md#verify-runner-revisions-in-fleet) on the authenticated Fleet snapshot and `fleet.updated` stream using the same OpenAPI schema.
  * `GET /v1/fleet/escalations` pages confirmed outstanding summaries for one repository and triggering agent without enlarging Fleet frames.
* Hosts `tests/store_conformance.rs`, including ADR 0017 topology and [work-level escalation](../fabrica-telemetry/README.md#work-level-escalations) parity checks against the in-memory reference, SQLite, and PostgreSQL (when `FABRICA_TEST_POSTGRES_URL` is set), plus SQLite restart, fresh-schema and upgrade tests.
  * Topology backfill checks cover mixed issue and run pages, empty projections, repository isolation, stale writes and resuming after a SQLite restart.
  * Rework backfill checks cover completed topology, unrecoverable history and repeated KPI summaries without per-issue event reads.
  * [Issue pagination](../fabrica-telemetry/README.md#issue-pagination) checks cover filtered traversal across timestamp ties and repositories, cursor parity, legacy continuation and invalid input.
  * [Delivery cost](../fabrica-telemetry/README.md#delivery-costs) checks cover cross-window work, human merges, peer models, nested retries, replay, incomplete usage and late evidence.
  * [Activity spend](../fabrica-telemetry/README.md#activity-spend) checks reconcile completion charges to period spend and cover cancellation, superseded parents, retries, handoffs, late merges and post-merge work.
  * `store_conformance/webhooks.rs` checks ADR 0024 receipt races, retries and retention across the same stores, plus SQL upgrade, rollback, stored fields and worker restart after commit, fact writes and lifecycle publication.
  * `store_conformance/webhook_api.rs` runs the binary on SQLite and opt-in PostgreSQL with signed deliveries, an unavailable REST server, concurrent duplicates, commit failures, a stalled subscriber and paused restart recovery.
  * Its [polling parity scenario](../../docs/operations.md#automated-evidence-without-github) compares final handoff lifecycles and milestone counts after a polling-only restart and REST backfill.
  * The same suite checks repository-scoped sweep checkpoints and compares HTTP backfill after a failed page and SQLite restart with uninterrupted polling.
  * The same suite compares repaired issue and PR histories and Fleet escalations with REST-only evidence, including equal-time label cycles, closure and reopening, duplicate deliveries and a transition at the refresh boundary.
  * Single-delivery projection checks cover runner and verified GitHub links, repository isolation and one visible merge snapshot per linked issue.
  * `store_conformance/merge_ci.rs` exercises migration, retry and replay of default-branch CI observations against synthetic GitHub REST responses.
  * `store_conformance/regressions.rs` checks maintainer authorization, evidence commits, withdrawals, coverage gaps and backfill of previously verified deliveries.
  * `store_conformance/reversals.rs` checks first-parent and inverse tree proof, landing windows, corrections and restartable history backfill.
  * `store_conformance/quality.rs` compares [post-merge quality](../../docs/operations.md#post-merge-quality) rates, coverage and contributor pages across stores, including corrections and observation deadlines.
  * `store_conformance/active_throughput.rs` compares verified completions and overlapping agent effort across stores, including the differences from legacy elapsed-time throughput.
  * `store_conformance/requirement_cost.rs` checks cross-window [original requirement costs](../fabrica-telemetry/README.md#original-requirement-costs), nested and retained parents, evidence conflicts and coverage.
