---
title: "ADR 0007: Software Factory Telemetry Database, Central State Ledger, and Outbox-First GitHub Writes"
description: Defines the Rust telemetry API service, SQLite/PostgreSQL storage, live agent heartbeat model, GitHub timeline and human-merge reconciliation, analytical and SSE query contracts, and phased central state ledger with outbox-first GitHub writes
author: Tim Park
ms.date: 2026-12-13
ms.topic: concept
subsystems:
  - agent
  - backlog
  - observability
keywords:
  - adr
  - telemetry
  - database
  - observability
  - heartbeat
  - state ledger
  - outbox
  - idempotency
  - sse
estimated_reading_time: 14
---

## Decision summary

* Status: Accepted (2026-12-11); amends [ADR 0004](./0004-backlog-schema-parser-and-lock-protocol.md) (Phase 2 Backlog conflict reconciliation) and [ADR 0005](./0005-outer-runner-runtime-packaging-and-adoption.md) (adds `crates/fabrica-telemetry`, `crates/fabrica-telemetry-sqlite`, and `crates/fabrica-telemetry-postgres`); amended 2026-12-11 by [ADR 0008](./0008-observability-web-ui-and-dashboard.md) (clarifies `--allow-insecure-no-auth` so `FABRICA_TELEMETRY_INGEST_TOKEN` remains enforced on `/v1/ingest/*` when set, and adds `fabrica-telemetry-api healthcheck`); amended 2026-12-12 by [ADR 0009](./0009-webapp-implementation-architecture.md) (adds deterministic OpenAPI 3.1.0 emission at `crates/fabrica-telemetry-api/openapi.json`); amended 2026-12-12 by [ADR 0010](./0010-deterministic-test-validity-and-suite-integrity.md) (excludes `source: "test_validity"` from `execution_baselines` projections); amended 2026-12-13 by [ADR 0012](./0012-rust-workspace-crate-architecture-and-testing.md) (codifies the four-kind dependency matrix, `UiAssetSource` composition wiring, and Binary-hosted multi-backend `TelemetryStore` conformance suites); amended 2026-12-12 by [ADR 0015](./0015-periodic-security-review-workflow-topology.md) (adds optional Phase 2 `workflow_watermarks` ledger storage for non-issue periodic workflows); amended 2026-12-13 to record the open-ended `StageId` / optional `WorkflowId` (default `feature_delivery`, `0002_workflow.sql`) telemetry compatibility boundary within `telemetry_schema_version: 1`, `GitHubTimelineReconciler` dynamic repository discovery, synthetic `pr.merged_reconciled` / `issue.completed_reconciled` close-out milestones, bounded HTTP timeouts, `401` token eviction, and graceful shutdown cancellation, plus constant-time SHA-256 bearer-token auth middleware and `TelemetryEventHub` SSE fan-out with canonical `seq` propagation and bounded `Last-Event-ID` replay; amended 2026-12-13 by [ADR 0017](./0017-workflow-topology-observability-and-longitudinal-progression.md) (adds read-side `TopologyDescriptor` contracts, deterministic backward/intra-phase loop attribution, migration `0003_topology_projections.sql`, `/v1/topologies*` endpoints, `workflow`/`sort` query extensions, and orthogonal loop-attribution fields on lifecycle/timeline DTOs); amended 2026-12-13 by [ADR 0018](./0018-factory-metrics-view-and-backlog-retirement.md) (adds optional `max_active_backlog_items` heartbeat/fleet reporting, migration `0004_factory_metrics.sql`, per-repo `conwip_capacity` rollup, additive first-pass/rework `PhaseBreakdownSummary` fields, `GET /v1/kpis/throughput`, and comma-separated `GET /v1/issues?status=` filtering); amended 2026-12-16 by [ADR 0024](./0024-github-app-webhooks.md) (adds signed webhook ingress, durable receipts, advisory SSE wakeups and webhook-assisted Phase 1 reconciliation with REST backfill); amended 2026-12-18 by [ADR 0033](./0033-conflict-aware-backlog-claims.md).
* Subsystems: `agent`, `backlog`, `observability`
* Fabrica delivers software factory observability and optional high-scale coordination in **two strictly decoupled phases**, keeping the baseline stateless GitHub-native runner (`observability.telemetry_api_url: null`, `ledger.mode: github`) unchanged for simple single-agent and small-pool adoption.
* **Phase 1 (Passive Observability — unblocks Issues #39 and #22):**
  * Extends `crates/fabrica-core` (**Contract** lib) with pure ingestion, heartbeat, query, timeline phase-decomposition, and rolling-baseline contracts—including validated open-ended `StageId` (`^[a-z][a-z0-9_]*$`) and optional `WorkflowId` (`^[a-z][a-z0-9_-]*$`, defaulting to `feature_delivery`) within `telemetry_schema_version: 1` while `fabrica-agent` keeps its internal 7-stage `Stage` enum closed—plus `TelemetryStore` and `GitHubTimelineClient` port traits; adds three focused **Implementation** libs—`crates/fabrica-telemetry-sqlite`, `crates/fabrica-telemetry-postgres`, and `crates/fabrica-telemetry`—plus `crates/fabrica-telemetry-api` (**Binary** bin, reserved by [ADR 0005](./0005-outer-runner-runtime-packaging-and-adoption.md)) injecting the concrete storage and `fabrica-github` adapters at the composition root.
  * Supports **SQLite (WAL mode)** by default (`crates/fabrica-telemetry-sqlite`) for zero-ops local and Docker Compose pools and **PostgreSQL 16+** (`crates/fabrica-telemetry-postgres`) behind the same `TelemetryStore` port for multi-host or high-retention deployments, with versioned forward-only embedded SQL migrations (`0001_init.sql`, additive `0002_workflow.sql`) and idempotent `event_id` ingestion (`ON CONFLICT DO NOTHING`) returning canonical persisted `seq` values (`IngestEventsOutcome.accepted_event_seqs`).
  * Adds non-blocking, best-effort HTTP batch telemetry shipping from `fabrica-observability` (alongside `stderr` NDJSON and OTLP metrics), periodic `runner.heartbeat` and `runner.stopped` events, consistent `agent` metric labeling across all 15 canonical `fabrica.*` metrics, and deterministic fleet liveness classification (`active`, `idle`, `stale`, `offline`, and defensive `unmonitored`).
  * Runs a read-only `GitHubTimelineReconciler` (backed by `HttpGitHubTimelineClient` with conditional `ETag` polling, bounded HTTP timeouts, automatic `401` installation-token cache eviction, and graceful shutdown cancellation) that supports explicit repository allowlists or dynamic store-driven repository discovery (`discover_target_repos()`), joins multi-agent `issue_trace_id` events with GitHub issue/PR milestones, decomposes wall-clock lead time and cycle time into explicit wait/execution phases, and emits synthetic `pr.merged_reconciled` and `issue.completed_reconciled` milestones to close out Stage 6 `pr.handoff_human_merge` lifecycles once a human merges the PR.
  * Exposes versioned read-only HTTP query endpoints (`/v1/fleet/agents`, `/v1/agents`, `/v1/agents/{agent}/activity`, `/v1/kpis/summary`, `/v1/issues`, `/v1/issues/{n}/timeline`, `/v1/reviews/effectiveness`, `/v1/locks/health`, `/v1/baselines/commands`, `/v1/baselines/ci`) with optional `repo` (all-repository aggregation when omitted) and optional `agent` slicing, protected by Axum read/ingest auth middleware using constant-time SHA-256 bearer-token comparison, plus a `Last-Event-ID`-resumable Server-Sent Events stream (`GET /v1/stream/events`) driven by an in-process `TelemetryEventHub` broadcast fan-out, bounded replay (`stream.resync_required` on overflow/lag), and graceful shutdown stream closure.
* **Phase 2 (Opt-In Central State Ledger & Outbox-First GitHub Writes):**
  * Adds opt-in `ledger.mode: api` so larger pools replace `O(N)` GitHub polling and per-agent lock contention with a central GitHub poller and transactional claim leases (`POST /v1/ledger/claims`) enforcing per-agent and repo-wide CONWIP limits while preserving GitHub Issues and PRs as the human-visible collaboration surface.
  * Routes automated GitHub mutations through a durable `github_outbox` queue with per-agent identity delegation, canonical `<!-- fabrica:idempotency v=1 key=<key> -->` deduplication markers on created PRs/comments/reviews, and eventually self-healing Backlog Issue reconciliation for sustained human UI edits ([ADR 0004](./0004-backlog-schema-parser-and-lock-protocol.md)).

## Context

[ADR 0003](./0003-stage-prompts-contracts-observability.md) defines ingestion-ready NDJSON runner telemetry (`telemetry_schema_version: 1`, `event_id`, deterministic `issue_trace_id`, lifecycle milestones, commit-lineage and environment comparability keys, build/CI timings, and reviewer-effectiveness events) plus 15 canonical `fabrica.*` metrics. [ADR 0004](./0004-backlog-schema-parser-and-lock-protocol.md) adds `backlog.*` and `lock.*` telemetry and defers eventually self-healing reconciliation of sustained concurrent human Backlog UI edits. [ADR 0005](./0005-outer-runner-runtime-packaging-and-adoption.md) reserves `crates/fabrica-telemetry-api` inside the unified Rust Cargo workspace so the telemetry service reuses `crates/fabrica-core` schemas at compile time, and [ADR 0006](./0006-github-app-agent-identities.md) introduces multi-agent GitHub App identity pools (`<slug>[bot]`).

Operating multi-agent pools exposes five concrete gaps that a stateless runner alone cannot solve cleanly:

1. **No real-time fleet view:** Operators cannot inspect what each agent in a pool is doing right now (`idle`, executing Stage 1–7, or stalled/crashed) without tailing individual container `stderr` streams. The planned Observability Web UI (Issue #39) needs live agent state and an incremental update stream.
2. **Incomplete "life of an issue" timelines:** Multi-agent work spans at least two independent containers (author and peer reviewer), restarts, and human pauses (`needs-triage`, `needs-clarification`, `needs-human`). When Stage 6 stops at `merge.require_human_paths` (`pr.handoff_human_merge`), no runner calls `gh pr merge`, leaving lead time, cycle time, and merge counts incomplete unless reconciled against GitHub's timeline.
3. **No rolling pre-merge vs. post-merge baselines:** Verifying whether merged changes delivered claimed build-time or CI improvements (Issue #22) requires querying normalized `(command_fingerprint, cache_state, host_profile)` and `(check_name, runner_label)` durations across `pr` and `main` commit lineages.
4. **Polling and lock contention at higher scale:** At 5–25+ concurrent agents or multiple repositories, every agent independently polling GitHub and contending on `refs/fabrica/locks/backlog` consumes rate limits and increases claim latency.
5. **Crash-safe write idempotency and Backlog conflict recovery:** Direct GitHub mutations can duplicate comments or PRs if a container crashes mid-HTTP-call, and bounded retries (`locks.max_verify_retries: 1`) cannot self-heal sustained concurrent human Backlog edits.

At the same time, Fabrica must preserve its low-friction adoption path: a team running 1–3 agents against a single repository should never be forced to deploy a database or coordinator just to run `fabrica run`.

## Decisions

### 1. Telemetry API service, storage backends, runner shipping, and ingestion pipeline

#### Crate architecture

Following [ADR 0005](./0005-outer-runner-runtime-packaging-and-adoption.md) and the repository's Rust crate-kind rules (Contract / Implementation / Binary):

* `crates/fabrica-core` (**Contract**, lib): remains pure and I/O-free. Owns `telemetry_schema_version: 1` event/metric/heartbeat structs, ingestion batch DTOs, read/query response DTOs, pure timeline phase-decomposition and percentile/baseline calculations, the `TelemetryStore` storage port trait, the `GitHubTimelineClient` read-only GitHub timeline/ETag port trait, and (in Phase 2) ledger/outbox contracts plus `GitHubOutboxClient` / per-agent token-provider port traits.
* `crates/fabrica-telemetry-sqlite` (**Implementation**, lib): depends only on `crates/fabrica-core`. Owns the concrete SQLite (WAL mode) `TelemetryStore` adapter and embedded forward-only SQLite migrations (`migrations/NNNN_*.sql`).
* `crates/fabrica-telemetry-postgres` (**Implementation**, lib): depends only on `crates/fabrica-core`. Owns the concrete PostgreSQL 16+ `TelemetryStore` adapter, embedded forward-only PostgreSQL migrations (`migrations/NNNN_*.sql`), and commit-safe `seq` watermark support for SSE replay.
* `crates/fabrica-telemetry` (**Implementation**, lib): depends only on `crates/fabrica-core` (never on sibling Implementation crates `crates/fabrica-github`, `crates/fabrica-telemetry-sqlite`, or `crates/fabrica-telemetry-postgres`). Owns the idempotent ingestion pipeline, live fleet state projector, read-only GitHub timeline reconciler (programmed against `TelemetryStore` and `GitHubTimelineClient`), Axum HTTP and SSE route handlers, and (in Phase 2) the central state ledger and outbox dispatcher (programmed against `TelemetryStore` and `GitHubOutboxClient`). Unit tests run against in-memory contract doubles with zero database driver dependencies.
* `crates/fabrica-telemetry-api` (**Binary**, bin): thin executable (`fabrica-telemetry-api`) acting as the composition root—limited to CLI/environment configuration, selecting and initializing `crates/fabrica-telemetry-sqlite` or `crates/fabrica-telemetry-postgres` from `FABRICA_TELEMETRY_DATABASE_URL`, optional `--migrate-only` execution, HTTP listener binding (default `127.0.0.1:8080`), graceful signal shutdown, injecting concrete `TelemetryStore` and `crates/fabrica-github` adapters (read-only App token minting + conditional `ETag` client in Phase 1; per-agent `AgentAppTokenProvider` + write adapter in Phase 2) into `crates/fabrica-telemetry`, and hosting cross-adapter integration and `TelemetryStore` conformance tests under `crates/fabrica-telemetry-api/tests/`.

#### Storage backends and migrations

* **SQLite (`crates/fabrica-telemetry-sqlite`, default for local and small-to-medium pools, ~1–15 agents):** Embedded SQLite configured with `journal_mode=WAL`, `synchronous=NORMAL`, `busy_timeout=5000`, and `foreign_keys=ON`, persisted to a single mounted file (default `./fabrica-telemetry.db` or `/var/lib/fabrica/telemetry.db` in containers). Requires zero external services.
* **PostgreSQL 16+ (`crates/fabrica-telemetry-postgres`, optional for multi-host or high-retention deployments):** Selected automatically when `FABRICA_TELEMETRY_DATABASE_URL` uses a `postgres://` or `postgresql://` scheme, implementing the same `TelemetryStore` contract trait in `crates/fabrica-core`.
* **Schema migrations:** Forward-only, versioned SQL scripts embedded in each storage adapter crate (`crates/fabrica-telemetry-sqlite/migrations/NNNN_*.sql` and `crates/fabrica-telemetry-postgres/migrations/NNNN_*.sql`), recorded in `schema_migrations(version, applied_at)`. Phase 1 ships `0001_init.sql` (base tables and indexes) and additive `0002_workflow.sql` (adding `workflow TEXT NOT NULL DEFAULT 'feature_delivery'` to `telemetry_events` and `agent_fleet_state`, plus `idx_telemetry_events_repo_workflow_ts` on `(repo, workflow, ts)` so existing rows backfill seamlessly within `telemetry_schema_version: 1`). Migrations run automatically at startup unless `--no-migrate` is passed; operators may run `fabrica-telemetry-api --migrate-only` in CI/CD before rolling out new replicas.

#### Phase 1 relational schema

* **Open-ended `StageId` and optional `WorkflowId` compatibility boundary ([ADR 0003](./0003-stage-prompts-contracts-observability.md)):** While `fabrica-agent` keeps its internal 7-stage `Stage` enum closed and exhaustively matched, `fabrica-core` telemetry contracts, heartbeats, storage schemas (`0002_workflow.sql`), and Telemetry API DTOs accept validated open-ended `StageId` (`^[a-z][a-z0-9_]*$`) and optional `WorkflowId` (`^[a-z][a-z0-9_-]*$`, defaulting to `feature_delivery` when omitted or `null`) within `telemetry_schema_version: 1`. This allows composable multi-stage workflows (such as [ADR 0015](./0015-periodic-security-review-workflow-topology.md)'s `security_review`) to stream events and fleet state without requiring breaking schema bumps.
* `telemetry_events`: append-only canonical event log with `event_id TEXT PRIMARY KEY` (idempotent `INSERT ... ON CONFLICT (event_id) DO NOTHING`), columns `telemetry_schema_version`, `ts`, `level`, `event`, `agent`, `repo`, `run_id`, `workflow` (`NOT NULL DEFAULT 'feature_delivery'`), `stage` (open-ended `StageId`), `issue_number`, `issue_trace_id`, `pr_number`, `base_sha`, `head_sha`, `merge_commit_sha`, `copilot_session_id`, `fields_json`, and `seq INTEGER` (monotonic ingestion sequence returned in insertion order via `TelemetryStore::ingest_events` as `IngestEventsOutcome.accepted_event_seqs` for SSE fan-out and `Last-Event-ID`; on PostgreSQL, `PostgresTelemetryStore::ingest_events` acquires a transaction-scoped advisory lock—`pg_advisory_xact_lock` on key `0x6661_6272_7365_7131` / `"fabrseq1"`—so `seq` assignment order strictly matches commit visibility order). Indexed on `(repo, issue_trace_id, ts)`, `(repo, agent, ts)`, `(agent, ts)`, `(event, ts)`, `(repo, head_sha)`, `(repo, merge_commit_sha)`, and `(repo, workflow, ts)`.
* `telemetry_metrics`: ingested canonical `MetricRecord` samples keyed by `metric_id TEXT PRIMARY KEY` (`name`, `kind`, `value`, `ts`, `repo`, `agent`, `labels_json`) for SQL aggregation when an external Prometheus/OTel backend is not deployed.
* `agent_fleet_state`: materialized latest snapshot per `(repo, agent)` storing `run_id`, `runner_version`, `host_profile_json`, `reported_state`, `workflow` (`NOT NULL DEFAULT 'feature_delivery'`), `stage` (open-ended `StageId`), `stage_started_at`, `issue_number`, `issue_trace_id`, `pr_number`, `model`, `active_issue_count`, `polling_interval_seconds`, `heartbeat_interval_seconds`, `last_error`, `last_seen_at`, and `stopped_at`. Indexed on `(agent, last_seen_at)` for fast cross-repo lookups of a single agent identity.
* `github_timeline_events`: normalized milestones fetched from GitHub deduplicated by `(repo, entity_type, entity_number, github_event_id)` (`event_type`, `actor`, `label_name`, `pr_number`, `merge_commit_sha`, `state_reason`, `occurred_at`).
* `issue_lifecycles`: materialized per-`(repo, issue_number)` summary (`issue_trace_id`, `status`, `owner_agent`, `pr_number`, `issue_created_at`, `triage_completed_at`, `first_claimed_at`, `pr_opened_at`, `handoff_at`, `merged_at`, `closed_at`, `merged_by`, decomposed phase durations, `rework_ms`, `rework_rounds`, `review_rounds`, `escalation_count`, `total_ai_credits`, `total_input_tokens`, `total_output_tokens`, `updated_at`).
* `issue_participants`: normalized multi-agent participation projection keyed by `(repo, issue_number, agent, role)` (`issue_trace_id`, `role` in `author | reviewer`, `first_seen_at`, `last_seen_at`), indexed on `(agent, last_seen_at)` and `(repo, issue_number)` so cross-repo agent work histories capture both authored issues and Stage 4 peer reviews without scanning `telemetry_events`.
* `execution_baselines`: normalized projection of `command.completed`, `ci.check.completed`, and `ci.run.completed` (`source`, `category`, `command_fingerprint`, `check_name`, `cache_state`, `host_profile_hash`, `runner_label`, `branch_context`, `base_sha`, `head_sha`, `merge_commit_sha`, `duration_ms`, `exit_code`, `conclusion`, `ts`) for fast rolling baseline queries.

#### Runner-to-API telemetry shipping

* `stderr` NDJSON logging and OTLP metrics export remain unchanged.
* `.fabrica/config.yml` gains optional additive settings under `observability`:

  ```yaml
  observability:
    telemetry_api_url: null          # Optional base URL (e.g., http://telemetry-api:8080); null disables HTTP shipping
    telemetry_batch_size: 50         # Max events per HTTP batch POST
    telemetry_flush_interval_ms: 2000
    telemetry_buffer_capacity: 2000  # Bounded in-memory ring buffer; oldest non-milestone events drop on overflow
    heartbeat_interval_seconds: 30   # Periodic runner.heartbeat interval (>= 5 when telemetry_api_url is set; 0 disables periodic heartbeats only when telemetry_api_url is null)
  ```

* Environment overrides: `FABRICA_TELEMETRY_API_URL` and optional `FABRICA_TELEMETRY_INGEST_TOKEN` (sent as `Authorization: Bearer <token>` and registered with `SecretRedactor`).
* `fabrica-observability` fans out every redacted `LogRecord` synchronously to `stderr` and asynchronously into a bounded background shipper that posts JSON batches (optionally gzip-compressed) to `POST /v1/ingest/events` (and `MetricRecord` batches to `POST /v1/ingest/metrics`).
* **Strict failure isolation:** HTTP shipping timeouts (default 5s) or API downtime **never** block or abort an Issue Agent stage. Backoff caps at 30s; if the ring buffer saturates, the shipper drops the oldest non-milestone events first (preserving `work.claimed`, `pr.opened`, `review.submitted`, `pr.handoff_human_merge`, `pr.merged`, `issue.completed`, and `escalation.triggered`) and logs a rate-limited `telemetry.ship_dropped` warning to `stderr`.
* **Idempotent backfill:** `POST /v1/ingest/ndjson` accepts raw `stderr` NDJSON streams (from log shippers or operator replay) and deduplicates every record by `event_id`.
* **Redaction and payload bounds:** Records are redacted by `SecretRedactor` before leaving the runner; `fabrica-telemetry-api` enforces a defensive 64 KiB per-event size limit, validates `telemetry_schema_version == 1`, and applies pattern-based secret scrubbing before persistence.

### 2. Live agent liveness, heartbeat, and fleet status model

#### Canonical liveness events

Two additive events join the `telemetry_schema_version: 1` catalog in `crates/fabrica-core`:

* `runner.heartbeat` (`level: info` on state change, `level: debug` on periodic ticks — always forwarded to the HTTP shipper when `telemetry_api_url` is set even when `stderr` `log_level` is `info`): emitted every `observability.heartbeat_interval_seconds` (default `30`) and immediately on entering or leaving an active stage (including `workflow` / `stage` transitions). Carries correlation `workflow` (`WorkflowId`, defaulting to `feature_delivery`) and open-ended `stage` (`StageId`) alongside fields:
  * `state`: `"idle" | "active" | "draining"`
  * `runner_version`: SemVer string
  * `host_profile`: `HostProfile` (`os`, `arch`, `cpu_count`, `containerized`)
  * `stage_started_at`: RFC 3339 timestamp when `state == "active"`
  * `model`: active Copilot model identifier when executing a Copilot stage
  * `active_issue_count`: integer
  * `polling_interval_seconds`, `heartbeat_interval_seconds`: integers
  * `last_error`: optional truncated (<= 256 bytes), redacted summary of the most recent stage/poll error
* `runner.stopped` (`level: info` or `warn`): emitted on graceful `SIGTERM`/`SIGINT` exit, `--once` completion, or fatal startup/runtime error. Fields: `reason` (`"signal" | "completed_once" | "fatal_error"`), `exit_code`, and `uptime_ms`.

#### Consistent `agent` metric labeling

All 15 canonical `fabrica.*` metrics defined in [ADR 0003](./0003-stage-prompts-contracts-observability.md) carry an explicit `agent` label (the authenticated actor login, such as `octo-agent-alejandro[bot]`) alongside `repo`, ensuring both `fabrica-telemetry-api` and external OTel/Prometheus backends can slice throughput, latency, escalations, and AI credits per agent.

#### Fleet liveness classification

`crates/fabrica-telemetry` computes effective liveness deterministically at query time from `agent_fleet_state` and current server time `now`:

| Computed status | Condition                                                                                                                                     |
|-----------------|-----------------------------------------------------------------------------------------------------------------------------------------------|
| `active`        | `stopped_at IS NULL`, `heartbeat_interval_seconds > 0`, `reported_state == "active"`, and `now - last_seen_at <= stale_threshold`             |
| `idle`          | `stopped_at IS NULL`, `heartbeat_interval_seconds > 0`, `reported_state IN ("idle", "draining")`, and `now - last_seen_at <= stale_threshold` |
| `stale`         | `stopped_at IS NULL`, `heartbeat_interval_seconds > 0`, and `stale_threshold < now - last_seen_at <= offline_threshold`                       |
| `offline`       | `stopped_at IS NOT NULL`, or (`heartbeat_interval_seconds > 0` and `now - last_seen_at > offline_threshold`)                                  |
| `unmonitored`   | `stopped_at IS NULL` and `heartbeat_interval_seconds == 0` (defensive fallback so agents without periodic heartbeats never false-alert)       |

Default thresholds: `stale_threshold = max(3 * heartbeat_interval_seconds, 90s)` and `offline_threshold = max(10 * heartbeat_interval_seconds, 300s)`. `fabrica-runner` rejects `heartbeat_interval_seconds == 0` at startup (`fatal_config_error`) whenever `observability.telemetry_api_url` (or `FABRICA_TELEMETRY_API_URL`) is configured, requiring an interval of at least `5` seconds; the `unmonitored` status provides a defensive server-side fallback if a row with `heartbeat_interval_seconds == 0` is ever ingested. Because rows are keyed by `(repo, agent)` and track `run_id`, restarting a container with a new `run_id` immediately replaces stale state without leaving duplicate ghost agents.

### 3. Optional central state ledger (Phase 2)

Single-agent and small-pool deployments (1–5 agents) remain completely stateless and GitHub-native (`ledger.mode: github`, default). For larger pools or multi-repository factories, operators may opt into `ledger.mode: api`:

* **Central GitHub poller:** `fabrica-telemetry-api` runs one conditional-`ETag` poller (and optional GitHub webhook receiver) per configured repository, materializing open issues, Backlog table rows, prerequisites, and open PRs into `ledger_work_items` and `ledger_conwip_state`. Agent polling traffic drops from `O(N_agents)` to `O(1)`.
* **Transactional claim leases:** Agents call `POST /v1/ledger/claims` (`agent`, `repo`, `claim_kind`: `"issue" | "review"`, `target_number`, `head_sha`, `lease_ttl_seconds`) and `POST /v1/ledger/claims/{claim_id}/heartbeat` or `/release`. A single database transaction validates eligibility, prerequisite completion, `limits.max_active_issues_per_agent`, and repo-wide `limits.max_active_backlog_items`, granting an exclusive lease with monotonic fencing token (`lease_epoch`).
* **Human-first GitHub collaboration surface:** GitHub Issues, PRs, and the central Backlog Issue remain the authoritative human collaboration surface. Every accepted ledger claim or transition enqueues a GitHub projection in the outbox (Decision 4). Conversely, the central poller continuously reconciles human UI actions (manual issue reassignment, `needs-human` / `needs-clarification` labels, Backlog reprioritization, or manual issue closure) back into the ledger; explicit human overrides always win over pending agent leases.
* **No silent split-brain fallback:** When `ledger.mode: api` is enabled and the service is unreachable past `ledger.unavailable_grace_seconds`, agents pause new Stage 1 claims and log `ledger.unavailable` rather than falling back to `refs/fabrica/locks/backlog` automatically, preventing split-brain double claims. Operators can switch `ledger.mode` back to `github` explicitly during maintenance.

### 4. Outbox-first GitHub writes, Backlog reconciliation, and idempotency (Phase 2)

When `ledger.mode: api` is active, automated GitHub mutations use a durable transactional outbox:

* **Atomic enqueue (`github_outbox` table):** Each mutation (`backlog_patch`, `pr_create`, `pr_comment`, `pr_review`, `issue_comment`, `issue_label`, `issue_assign`, `pr_merge`) is inserted into `github_outbox` in the same transaction as the ledger state transition with:
  * `idempotency_key TEXT UNIQUE` (deterministic key such as `v1:<repo>:<action>:<entity>:<sha_or_round>`).
  * `actor_agent`: the originating agent login (`<slug>[bot]` or machine user).
  * `payload_json`, `status` (`pending | in_flight | succeeded | failed_permanent`), `attempt_count`, `next_attempt_at`, and `last_error`.
* **Per-repo serialized dispatcher with per-agent identity:** A single worker per repository drains `github_outbox` in FIFO/priority order while respecting GitHub primary and secondary rate limits (`Retry-After`, `X-RateLimit-Remaining`). To preserve [ADR 0002](./0002-issue-agent-lifecycle.md) and [ADR 0006](./0006-github-app-agent-identities.md) non-self-approval rules, the dispatcher invokes the `fabrica-core` `GitHubOutboxClient` / per-agent token-provider ports (backed by concrete `fabrica-github` adapters injected by `fabrica-telemetry-api`) so mutations execute with the originating `actor_agent` identity (either via agent-delegated short-lived tokens or a service-side per-agent GitHub App token provider).
* **Canonical idempotency markers on GitHub artifacts:** Every outbox-created PR body, issue/PR conversation comment, and PR review body embeds a single-line HTML marker:

  ```html
  <!-- fabrica:idempotency v=1 key=<idempotency_key> -->
  ```

  Before retrying any non-idempotent `POST` after a timeout or worker crash, the dispatcher queries the target issue/PR for an existing artifact containing `key=<idempotency_key>` (after stripping fenced code blocks) and, if present, marks the outbox entry `succeeded` without duplicating the mutation.
* **Eventually self-healing Backlog reconciliation ([ADR 0004](./0004-backlog-schema-parser-and-lock-protocol.md)):** All automated Backlog Issue row patches for a repository serialize through the outbox worker, eliminating agent-to-agent `refs/fabrica/locks/backlog` contention. The worker still acquires `refs/fabrica/locks/backlog` before editing the Backlog Issue to coordinate safely with human `./tools/backlog-lock` CLI sessions, applies [ADR 0004](./0004-backlog-schema-parser-and-lock-protocol.md) surgical row patches, and runs semantic post-write verification. If a human is actively editing the Backlog Issue in the GitHub web UI and verification fails, the outbox entry stays queued (`pending`) with bounded exponential backoff, re-validating human-override preconditions on each retry until the human edit settles—turning ADR 0004's bounded-retry diagnostic fallback into self-healing convergence without clobbering human intent.

### 5. End-to-end "life of an issue" timeline reconstruction and human-merge reconciliation

#### Multi-agent trace join and read-only GitHub reconciler (Phase 1)

* Every runner event for an issue carries the deterministic `issue_trace_id` defined in [ADR 0003](./0003-stage-prompts-contracts-observability.md), joining Stage 1–3 authoring, Stage 4 peer review(s), Stage 5 convergence, Stage 6 merge/handoff, and Stage 7 cleanup across all agents and restarts without shared runner state.
* `crates/fabrica-telemetry` runs a lightweight read-only `GitHubTimelineReconciler` programmed against `crates/fabrica-core`'s `GitHubTimelineClient` port trait; `crates/fabrica-telemetry-api` injects the concrete `HttpGitHubTimelineClient` (`crates/fabrica-github`) backed by the shared read-only GitHub App credential (`FABRICA_GITHUB_READ_APP_ID` + `FABRICA_GITHUB_READ_APP_KEY_FILE`, falling back to read-only `FABRICA_GITHUB_READ_TOKEN` or `GH_TOKEN`) with conditional `ETag` polling (default 60s for active/handoff issues, 300s sweep for recently updated issues).
* **Dynamic target repository discovery (`discover_target_repos()`):** When an explicit allowlist is configured via `--repos` / `FABRICA_TELEMETRY_REPOS`, reconciliation is restricted strictly to those repositories. When no allowlist is configured, `GitHubTimelineReconciler::discover_target_repos()` dynamically resolves target repositories on each pass from persisted `agent_fleet_state`, `issue_lifecycles`, and `issue_participants` rows, enabling zero-config multi-repo reconciliation as new agents ship telemetry. Issues carrying the configured central Backlog Issue label (`--backlog-label` / `FABRICA_TELEMETRY_BACKLOG_LABEL`, default `fabrica:backlog`) are excluded from `issue_lifecycles` materialization.
* **Bounded HTTP timeouts and automatic `401` token cache eviction:** `HttpGitHubTimelineClient` configures pure-Rust `rustls` (`reqwest`) with explicit default timeouts (`10s` TCP connect, `30s` per request; overridable via `with_timeouts`) so hung upstream connections cannot stall reconciliation passes. Per-repository read-only GitHub App installation tokens are cached and proactively refreshed 5 minutes before expiry; if GitHub responds `401 Unauthorized` (for example after token revocation or clock skew), the client automatically evicts the failed cached token for that repository and retries once with a freshly minted installation token.
* **Authoritative GitHub milestones and safe ETag caching:** The reconciler ingests authoritative GitHub timestamps that no runner observes directly: `issue.created_at`, `labeled`/`unlabeled` transitions for `needs-triage`, `needs-clarification`, `needs-human`, and `needs-review`, linked PR `merged_at`/`merged_by`/`merge_commit_sha`, and `issue.closed_at`/`state_reason`. Response `ETag`s are persisted in memory only after `TelemetryStore::upsert_issue_lifecycle` succeeds so a transient storage failure never causes subsequent polls to short-circuit on `304 Not Modified`.
* **Synthetic human-merge close-out milestones:** When Stage 6 emits `pr.handoff_human_merge` (reserved-path gate), `issue_lifecycles.status` transitions to `awaiting_human_merge`. When the reconciler observes `pr.merged_at != null` on GitHub (and no `pr.merged` or `pr.merged_reconciled` event exists for the issue), it emits and persists a synthetic `pr.merged_reconciled` `LogRecord` (`agent: "github-reconciler"`, `run_id: "reconciler"`, deterministic idempotent `event_id: reconciled:<repo>:issue:<n>:pr:<pr>:merged`, timestamped at GitHub's `merged_at`, carrying `reconciled: true`, `merged_at`, `merged_by`, `merge_commit_sha`, `handoff_at`, `lead_time_ms`, `cycle_time_ms`, and `human_wait_ms`). When `closed_at` is observed (and no `issue.completed` or `issue.completed_reconciled` event exists), it similarly emits `issue.completed_reconciled` (`event_id: reconciled:<repo>:issue:<n>:completed`, timestamped at `closed_at`, carrying `reconciled: true`, `closed_at`, `state_reason`, `merged_by`, `lead_time_ms`, `cycle_time_ms`, and `human_wait_ms`). Both synthetic events are persisted via `TelemetryStore::ingest_events` and broadcast through `TelemetryEventHub` alongside `lifecycle.updated`, finalizing `lead_time_ms`, `cycle_time_ms`, and `human_wait_ms` accurately even though no runner executed `gh pr merge`.
* **Graceful shutdown cancellation:** `GitHubTimelineReconciler::run_until_shutdown(watch::Receiver<bool>)` uses biased `tokio::select!` across both polling intervals and in-flight active/sweep passes so `SIGTERM`/`SIGINT` cancels background reconciliation promptly without waiting for an entire pass to finish, allowing `fabrica-telemetry-api` to await the reconciler task cleanly during shutdown.

#### Wall-clock phase decomposition

A pure, deterministic state-interval calculator in `crates/fabrica-core` merges sorted runner events and GitHub timeline milestones for an `issue_trace_id` into non-overlapping wall-clock buckets so phase durations sum cleanly to **Lead Time** (`issue.created_at -> merged_at` or `closed_at`) and **Cycle Time** (`first work.claimed -> merged_at` or `closed_at`):

| Phase bucket                | Interval definition                                                                                                  |
|-----------------------------|----------------------------------------------------------------------------------------------------------------------|
| `pre_claim_triage_wait_ms`  | `issue.created_at` to `needs-triage` label removal (`0` if never labeled `needs-triage`)                             |
| `pre_claim_backlog_wait_ms` | Triage completion (or `issue.created_at`) to first `work.claimed`                                                    |
| `active_agent_execution_ms` | Non-overlapping runner stage execution intervals (sub-attributed into `copilot_llm_ms` and `local_checks_ms`)        |
| `remote_ci_wait_ms`         | Intervals waiting on remote GitHub Actions CI (`ci.run.completed` / `ci_wait_ms`) outside active local execution     |
| `peer_review_queue_wait_ms` | Intervals from PR review-ready (`needs-review` + green CI when `review.wait_for_ci: true`) to Stage 4 reviewer claim |
| `human_wait_ms`             | Intervals while `needs-clarification`, `needs-human`, or `pr.handoff_human_merge` is active until cleared or merged  |
| `unattributed_gap_ms`       | Residual inter-poll or restart gaps outside active execution, CI, review queue, and human wait                       |

In addition, `rework_ms` and `rework_rounds` are computed as an orthogonal attribution slice covering execution, CI, and review intervals occurring after the first `CHANGES_REQUESTED` review or first `ci_fix`/`conflict_resolution` attempt, avoiding double-counting in stacked phase charts while exposing rework cost directly.

### 6. Analytical and live query contracts (for Issues #39 and #22)

`crates/fabrica-telemetry-api` exposes a versioned JSON HTTP API under `/v1/` with strict separation between read-only query routes, ingestion routes, and (Phase 2) ledger write routes.

#### Phase 1 read-only query endpoints

All collection and analytical endpoints accept optional `?repo=<owner/name>&agent=<actor>&from=<rfc3339>&to=<rfc3339>` (defaulting to the last 7 days for fleet/health views and 30 days for KPIs/baselines) and cursor pagination (`?limit=50&cursor=...`) on list endpoints. Omitting `repo` aggregates across **all repositories** ingested by the service (enabling multi-repo factory and cross-repo per-agent slicing), while supplying `repo` narrows results to a single repository. Only single-issue lookups (`GET /v1/issues/{issue_number}/timeline`) require `?repo=<owner/name>` because issue numbers are repository-scoped. Path segments carrying bot logins (`{agent}`, such as `octo-agent-alejandro[bot]`) use standard RFC 3986 percent-encoding (`octo-agent-alejandro%5Bbot%5D`):

* `GET /v1/health`: service status, storage backend (`sqlite` | `postgres`), active schema migration version, and last GitHub reconciler sync timestamp per repo.
* `GET /v1/fleet/agents`: live per-`(repo, agent)` fleet snapshot (`repo`, `agent`, `run_id`, `runner_version`, `status`, `workflow`, `stage`, `stage_started_at`, `elapsed_stage_ms`, `issue_number`, `issue_trace_id`, `pr_number`, `model`, `active_issue_count`, `host_profile`, `last_seen_at`, `last_error`), optionally filtered by `repo` and/or `agent`.
* `GET /v1/agents`: cross-repo (or single-repo when `?repo=` is set) agent roster grouped by unique `agent` identity, returning each agent's rolled-up liveness status (`active > stale > idle > unmonitored > offline`), active repositories, `active_issue_count`, authored issues, merged PRs, Stage 4 peer reviews submitted, escalations, total AI credits, and `last_seen_at`.
* `GET /v1/agents/{agent}/activity`: per-agent cross-repo (or `?repo=`-filtered) drill-down returning every live `(repo, agent)` fleet state row for `{agent}`, per-repo and aggregate activity totals (authored issues, merged PRs, reviews submitted, escalations, active execution ms, AI credits/tokens), recent participated issues across repos (tagged with `repo` and `author`/`reviewer` roles from `issue_participants`), and cursor-paginated recent runner events (`telemetry_events` via `(agent, ts)`).
* `GET /v1/kpis/summary`: merge throughput (`merged_prs`, `human_merged_prs`), `lead_time_ms` and `cycle_time_ms` distributions (`p50`, `p90`, `p95`, `mean`), mean/p50 phase-wait breakdown across the 7 buckets plus `rework_ms`, escalation counts by reason, total and per-merge AI spend (`total_ai_credits`, `credits_per_merge`, `tokens_per_merge`), and active CONWIP / backlog anomaly counts (`backlog.row_malformed`, `backlog.prerequisite_anomaly`), sliceable by optional `repo` and/or `agent`.
* `GET /v1/issues`: paginated list of tracked issues (each carrying `repo`) with lifecycle status, owner, PR number, lead/cycle time, phase totals, rework rounds, and credits; filterable by optional `repo`, `status`, `agent`, and `role` (`any | author | reviewer`, defaulting to `any` when `agent` is set via `issue_participants`).
* `GET /v1/issues/{issue_number}/timeline?repo=<owner/name>`: full chronological "life of an issue" drill-down joined by `issue_trace_id`, returning unified runner events, reconciled GitHub milestones, computed phase spans, and per-stage model/credit/duration breakdown (`repo` required).
* `GET /v1/reviews/effectiveness`: reviewer signal-to-noise and model calibration grouped by `(author_model, reviewer_model)` with findings counts, disposition rates (`fixed`, `disputed`, `deferred`), first-pass approval rate, rework rounds, and `review_queue_wait_ms` p50/p90, sliceable by optional `repo` and/or `agent`.
* `GET /v1/locks/health`: backlog lock acquisition counts, contention rate, stale-lock deletions, exhaustion events, conflict retries, and `lock_wait_ms` / `lock_hold_ms` p50/p90 (across all repos when `repo` is omitted, or a single repo when set).
* `GET /v1/baselines/commands` and `GET /v1/baselines/ci`: rolling pre-merge (`branch_context=pr`) and post-merge (`branch_context=main`) duration distributions (`count`, `p50`, `p90`, `mean`, recent samples with `merge_commit_sha`) grouped by `(command_fingerprint, cache_state, host_profile)` or `(check_name, runner_label)`—serving both Issue #39 trend charts and Issue #22 soak evaluation.

#### Live-update stream (SSE)

* `GET /v1/stream/events?topics=fleet,lifecycle,events[&repo=<owner/name>][&agent=<actor>]` returns a standard `text/event-stream` Server-Sent Events stream with `id: <seq>` and typed event names (`fleet.updated`, `lifecycle.updated`, `telemetry.event`, `stream.heartbeat`, `stream.resync_required`). Both `repo` and `agent` filters are optional: omitting `repo` streams updates across all repositories, and providing `agent` narrows frames to that agent across one or all repositories.
* **In-process `TelemetryEventHub` fan-out and canonical `seq` propagation:** `crates/fabrica-telemetry` decouples telemetry producers (`TelemetryIngestionService` and `GitHubTimelineReconciler`) from HTTP transport via an in-process `tokio::sync::broadcast` hub (`TelemetryEventHub`, default channel capacity `1,024`) carrying `StreamNotification::{TelemetryEvent, FleetUpdated, LifecycleUpdated}`. `TelemetryStore::ingest_events` returns canonical store-assigned `(event_id, seq)` pairs (`IngestEventsOutcome.accepted_event_seqs`) so published `telemetry.event` (and ingestion-triggered `fleet.updated` / synthetic-milestone `lifecycle.updated`) frames carry exact persisted sequence numbers.
* **Race-free bounded `Last-Event-ID` replay and resync:** When a client connects with `Last-Event-ID`, `spawn_sse_stream` subscribes to `TelemetryEventHub` synchronously **before** querying `TelemetryStore::list_events_after_seq(..., after_seq, replay_window + 1)` so concurrent commits during replay are buffered rather than lost. Replayed `telemetry.event` rows advance `replay_cutoff_seq`, and subsequent buffered broadcast `telemetry.event` notifications with `seq <= replay_cutoff_seq` are dropped to prevent duplicates. If `Last-Event-ID` is malformed (`invalid_last_event_id`), missed events exceed the configured replay window (`replay_window_exceeded`; default `1,000` via `--stream-replay-window` / `FABRICA_TELEMETRY_STREAM_REPLAY_WINDOW`), the replay store query fails (`replay_store_error`), a slow subscriber lags the broadcast ring buffer (`stream_lagged`), or the client reconnects with `Last-Event-ID` while subscribed to live projection topics (`fleet` or `lifecycle`, emitting `projection_topic_reconnect` after any replayed `telemetry.event` frames), the server emits a `stream.resync_required` event (`reason`, `last_event_id`, `replay_window`) instructing clients to execute a full REST snapshot refresh.
* **Keep-alives and graceful shutdown:** The stream emits typed `stream.heartbeat` frames (`server_time`, `last_seq`) on a configurable interval (default `15s` via `--stream-heartbeat-interval-ms` / `FABRICA_TELEMETRY_STREAM_HEARTBEAT_INTERVAL_MS`) so reverse proxies do not drop idle connections, and observes the shared `watch::Receiver<bool>` shutdown signal (`TelemetryServerConfig::shutdown`) so active SSE connections terminate cleanly during `axum::serve(...).with_graceful_shutdown(...)` (Issue `#174`).
* **Projection-topic reconnect boundary and PostgreSQL commit-safe `seq` watermark:** `Last-Event-ID` replays persisted `telemetry.event` rows from `telemetry_events`, while `fleet.updated` and `lifecycle.updated` are live projection notifications (with reconciled lifecycle updates carrying `seq: None` when no synthetic event is emitted); reconnecting with `Last-Event-ID` on `fleet` or `lifecycle` always emits `stream.resync_required` (`reason: "projection_topic_reconnect"`, unless superseded by `replay_window_exceeded` / `replay_store_error`) so clients refresh REST projections and never silently miss updates across short disconnects (Issue `#175`). On PostgreSQL, `PostgresTelemetryStore::ingest_events` serializes `seq` assignment with a transaction-scoped advisory lock (`pg_advisory_xact_lock`, key `0x6661_6272_7365_7131` / `"fabrseq1"`) so `seq` order matches commit visibility order, with dedicated concurrent out-of-order commit visibility verification for `list_events_after_seq` / SSE replay tracked in Issue `#176`.

#### Ingestion and auth boundaries

* `POST /v1/ingest/events`, `POST /v1/ingest/metrics`, and `POST /v1/ingest/ndjson` accept telemetry from runners or log collectors with an 8 MiB request body ceiling (`MAX_HTTP_BODY_BYTES`).
* Default bind address is `127.0.0.1:8080`. When bound to a non-loopback interface, `fabrica-telemetry-api` requires bearer-token authentication on both `/v1/ingest/*` (`FABRICA_TELEMETRY_INGEST_TOKEN`) and read-only `/v1/*` query and SSE routes (`FABRICA_TELEMETRY_READ_TOKEN`, falling back to `FABRICA_TELEMETRY_INGEST_TOKEN` when a distinct read token is not set), refusing to start unauthenticated unless `--allow-insecure-no-auth` is explicitly passed for isolated private networks (per [ADR 0008](./0008-observability-web-ui-and-dashboard.md), `--allow-insecure-no-auth` opens read routes only when `FABRICA_TELEMETRY_READ_TOKEN` is unset while continuing to enforce `FABRICA_TELEMETRY_INGEST_TOKEN` on `/v1/ingest/*` whenever configured).
* **Axum auth middleware and constant-time SHA-256 verification:** `crates/fabrica-telemetry` enforces authentication via dedicated Axum route-layer middleware (`require_ingest_auth` on `/v1/ingest/*` and `require_read_auth` on read-only `/v1/*` including `/v1/stream/events`), returning `401 Unauthorized` with `WWW-Authenticate: Bearer` and a structured JSON `ApiErrorResponse` on missing or invalid credentials. Expected and supplied bearer tokens are hashed with SHA-256 and compared across their fixed 32-byte digests using constant-time bitwise XOR accumulation (`constant_time_token_eq`) so neither token length nor prefix similarity leaks via timing side channels. `GET /v1/health` remains unauthenticated (returning only coarse health, backend, migration version, and per-repo sync timestamps without repository telemetry) for container health checks. Browser dashboards (#39) using `EventSource` should inject the read token server-side via a reverse proxy or BFF rather than passing long-lived tokens in URL query parameters. Read-only `/v1/*` query and SSE routes are strictly read-only and never hold write-capable GitHub credentials in Phase 1.

### 7. Phased delivery boundary (Phase 1 observability vs. Phase 2 state ledger and outbox)

| Dimension                  | Phase 1: Passive Observability (default target)                             | Phase 2: Central State Ledger & Outbox (opt-in)                               |
|----------------------------|-----------------------------------------------------------------------------|-------------------------------------------------------------------------------|
| Runner GitHub writes       | Direct via `fabrica-github` + `refs/fabrica/locks/backlog` (unchanged)      | Routed through `github_outbox` with idempotency markers                       |
| Runner claiming & CONWIP   | GitHub-native Stage 1 Tiers 1–3 (ADRs 0002, 0004, 0006)                     | Transactional `POST /v1/ledger/claims` leases (`ledger.mode: api`)            |
| Telemetry API credentials  | Read-only GitHub App (for timeline/human-merge reconciliation)              | Adds per-agent write credential delegation for outbox dispatch                |
| Failure blast radius       | Zero impact on Issue Agent execution if telemetry API is down               | Pauses new Stage 1 claims while ledger is unavailable (no split-brain)        |
| Downstream unblocked work  | Unblocks Issue #39 (Observability Web UI) and Issue #22 (Soak Verification) | Scales pools to 10–25+ agents and multi-repo factories without lock pressure  |

Phase 1 ships independently with no dependency on Phase 2 tables, endpoints, or runner claiming changes. Phase 2 extends `crates/fabrica-telemetry-sqlite`, `crates/fabrica-telemetry-postgres`, `crates/fabrica-telemetry`, and `crates/fabrica-telemetry-api` via additive migrations (`0003_ledger_outbox.sql`) and feature-gated routes without breaking any Phase 1 query contract.

## Alternatives considered

### 1. External-only observability stack (Grafana + Loki + Prometheus + Tempo)

Relying exclusively on generic log/metric/trace backends avoids writing a Rust telemetry API service, but cannot natively perform read-only GitHub human-merge reconciliation, deterministic `issue_trace_id` wall-clock phase decomposition across GitHub labels and runner events, or `(command_fingerprint, host_profile)` pre/post-merge baseline queries for Issue #22—nor can it evolve into Phase 2's transactional state ledger and outbox. Fabrica continues exporting OTLP metrics and `stderr` NDJSON so teams with existing Grafana stacks can integrate them alongside `fabrica-telemetry-api`.

### 2. DuckDB as the primary operational database

DuckDB offers fast analytical queries, but its single-writer process model and lack of transactional row-level concurrency make it poorly suited for concurrent runner ingestion, live fleet heartbeats, concurrent HTTP/SSE reads, and Phase 2 transactional claim leases and outbox queues. SQLite (WAL) for local/small pools and PostgreSQL for larger pools satisfy both operational writes and analytical aggregates cleanly while keeping offline Parquet/DuckDB export straightforward if needed later.

### 3. Shipping the central state ledger and outbox in Phase 1

Coupling write-path coordination into Phase 1 would delay live agent fleet visibility (Issue #39) and post-merge baseline queries (Issue #22), add operational complexity to the proven stateless runner, and force every adopting repository to run a stateful coordinator before getting basic observability. Splitting Phase 1 (passive, read-only) from Phase 2 (opt-in active coordination) delivers immediate operator value with zero write-path risk.

### 4. WebSockets instead of Server-Sent Events (SSE)

WebSockets add bidirectional framing, proxy upgrade configuration, and custom reconnection logic even though Phase 1 dashboards are strictly read-only. SSE uses standard HTTP, provides built-in `EventSource` reconnection with `Last-Event-ID`, and traverses corporate reverse proxies cleanly.

## Consequences

* **Immediate operator visibility with zero baseline regressions:** Teams running 1–5 agents keep the stateless GitHub-native runner unchanged by default and can add Phase 1 telemetry + live fleet visibility with a single SQLite-backed `fabrica-telemetry-api` binary or container.
* **Compile-time schema unity:** Reusing `crates/fabrica-core` guarantees that runner NDJSON events, heartbeat payloads, phase-decomposition logic, and API responses never drift out of sync.
* **Complete issue accounting:** Read-only GitHub timeline reconciliation closes the gap from [ADR 0003](./0003-stage-prompts-contracts-observability.md) for Stage 6 human-merged reserved-path PRs and exposes accurate wait-time breakdowns.
* **Added maintenance surface:** Phase 1 introduces four focused workspace crates (`crates/fabrica-telemetry-sqlite`, `crates/fabrica-telemetry-postgres`, `crates/fabrica-telemetry`, `crates/fabrica-telemetry-api`) and dual SQLite/PostgreSQL migrations that must both be covered in CI conformance tests.
* **Modest read-only GitHub API budget:** The Phase 1 reconciler uses conditional `ETag` polling against GitHub's timeline APIs; large multi-repo deployments should tune poll intervals or enable GitHub webhooks in Phase 2.
* **Phase 2 availability requirement:** When operators opt into `ledger.mode: api`, `fabrica-telemetry-api` becomes a coordination dependency for new Stage 1 claims (mitigated by explicit fail-safe pause semantics and documented fallback to `ledger.mode: github`).

## Follow-up decisions

### Phase 1 implementation stories (Passive Observability — unblocks #39 and #22)

1. **Runner telemetry shipping, heartbeats, and `agent` metric labeling (`fabrica-core`, `fabrica-observability`, `fabrica-agent`, `fabrica-runner`):**
   * Add `runner.heartbeat` and `runner.stopped` event types, ingestion batch DTOs, query DTOs, `TelemetryStore` and `GitHubTimelineClient` port traits, and pure timeline phase-decomposition + rolling-baseline calculations to `crates/fabrica-core`.
   * Attach the `agent` label to all 15 canonical `fabrica.*` metrics in `crates/fabrica-observability` / `crates/fabrica-agent`.
   * Add `observability.telemetry_api_url`, batching, buffer, and `heartbeat_interval_seconds` config fields (rejecting `0` when `telemetry_api_url` is set) plus `FABRICA_TELEMETRY_API_URL` / `FABRICA_TELEMETRY_INGEST_TOKEN` env overrides.
   * Implement the non-blocking bounded-ring-buffer HTTP batch shipper and periodic heartbeat task in `fabrica-observability` / `fabrica-runner` with strict failure isolation and unit tests.
2. **Telemetry storage adapters, migrations, and ingestion service (`crates/fabrica-telemetry-sqlite`, `crates/fabrica-telemetry-postgres`, `crates/fabrica-telemetry`):**
   * Scaffold `crates/fabrica-telemetry-sqlite` and `crates/fabrica-telemetry-postgres` (Implementation libs depending only on `crates/fabrica-core`) implementing `TelemetryStore` with embedded forward-only migrations (`0001_init.sql`) and commit-safe `seq` watermark support for PostgreSQL SSE replay.
   * Scaffold `crates/fabrica-telemetry` (Implementation lib depending only on `crates/fabrica-core`) implementing idempotent `event_id` event/metric/NDJSON ingestion, 64 KiB payload bounds, defensive secret scrubbing, live `agent_fleet_state` projection (`active`/`idle`/`stale`/`offline`/`unmonitored`), `issue_participants` (`author`/`reviewer`) projection, and `execution_baselines` projection against `TelemetryStore` contract doubles.
3. **Read-only GitHub timeline reconciler and human-merge close-out (`crates/fabrica-github`, `crates/fabrica-telemetry`):**
   * Implement the `GitHubTimelineClient` adapter in `crates/fabrica-github` using the shared read-only GitHub App credential and conditional `ETag` polling, and wire the background reconciler in `crates/fabrica-telemetry` (programmed against `TelemetryStore` and `GitHubTimelineClient`) to ingest issue/PR timeline milestones, close out `pr.handoff_human_merge` lifecycles upon human merge, and materialize `issue_lifecycles` using `fabrica-core`'s phase-decomposition calculator.
4. **Telemetry API binary, query contracts, SSE stream, and container packaging (`crates/fabrica-telemetry-api`, `deploy/`):**
   * Scaffold `crates/fabrica-telemetry-api` (Binary) wiring CLI/env config, selecting and initializing `crates/fabrica-telemetry-sqlite` or `crates/fabrica-telemetry-postgres`, running database migrations, injecting concrete `TelemetryStore` and `fabrica-github` adapters into `crates/fabrica-telemetry`, exposing `/v1/health`, `/v1/ingest/*`, read-only `/v1/*` analytical/live query endpoints, and `GET /v1/stream/events` SSE with `Last-Event-ID` replay, and hosting shared `TelemetryStore` conformance tests in `crates/fabrica-telemetry-api/tests/`.
   * Enforce `127.0.0.1:8080` default bind and bearer-token auth for non-loopback ingestion (`FABRICA_TELEMETRY_INGEST_TOKEN`) and read/SSE routes (`FABRICA_TELEMETRY_READ_TOKEN`, fallback to ingest token); add container target / `deploy/compose.example.yml` service profile and integration tests.

### Phase 2 implementation stories (Opt-In Central State Ledger and Outbox — decoupled from Phase 1)

1. **Central state ledger and transactional claim leases (`ledger.mode: api`):**
   * Add `0003_ledger_outbox.sql` migrations, central per-repo GitHub poller, `POST /v1/ledger/claims` transactional leasing with CONWIP and prerequisite enforcement, human-override reconciliation, and runner ledger client adapter with fail-safe pause on unavailability.
2. **Outbox-first GitHub writes, idempotency markers, and self-healing Backlog reconciliation:**
   * Implement `github_outbox` enqueueing, per-repo serialized dispatcher with per-agent identity delegation, `<!-- fabrica:idempotency v=1 key=<key> -->` duplicate suppression on crash recovery, and exponential-backoff Backlog UI conflict reconciliation superseding [ADR 0004](./0004-backlog-schema-parser-and-lock-protocol.md)'s bounded-retry diagnostic fallback.

### Downstream ADRs unblocked by Phase 1

* **Observability Web UI, live agent fleet view, and dashboard deployment** consuming Phase 1's `/v1/*` query API and SSE stream (tracked in Issue #39).
* **Post-merge outcome verification, production telemetry ingestion, and soak evaluation** consuming Phase 1's `/v1/baselines/commands` and `/v1/baselines/ci` contracts (tracked in Issue #22).
