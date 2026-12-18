---
title: "ADR 0012: Rust Workspace Four-Kind Crate Architecture, Dependency Matrix, and Composition-Root Testing"
description: Defines Fabrica's four-kind Rust crate architecture (Kit, Contract, Implementation, Binary), workspace dependency matrix, crate map, port-trait composition wiring, multi-backend conformance testing, and workspace safety and quality posture
author: Tim Park
ms.date: 2026-12-13
ms.topic: concept
subsystems:
  - repo
  - agent
  - observability
keywords:
  - adr
  - rust
  - cargo workspace
  - crate architecture
  - dependency matrix
  - port traits
  - composition root
  - conformance testing
estimated_reading_time: 12
---

## Decision summary

* Status: Accepted (2026-12-13); amends [ADR 0005](./0005-outer-runner-runtime-packaging-and-adoption.md) (reconciles Section 3 monorepo crate layout and boundary rules with the 11-crate four-kind workspace) and [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md) (codifies the four-kind dependency matrix, `UiAssetSource` composition wiring, and Binary-hosted multi-backend `TelemetryStore` conformance suites)
* Subsystems: `repo`, `agent`, `observability`
* Every crate in Fabrica's Cargo workspace belongs to exactly one of four architectural kinds—**`Kit`**, **`Contract`**, **`Implementation`**, or **`Binary`**—governed by a strict acyclic workspace dependency matrix enforced uniformly across `[dependencies]`, `[dev-dependencies]`, `[build-dependencies]`, and target-specific tables with zero sibling-implementation edges and no allowlists.
* The workspace comprises **12 crates** (`Cargo.toml`): one **`Contract`** crate (`fabrica-core`), nine **`Implementation`** crates (`fabrica-git`, `fabrica-github`, `fabrica-observability`, `fabrica-copilot`, `fabrica-agent`, `fabrica-stage-decomposition`, `fabrica-telemetry`, `fabrica-telemetry-sqlite`, `fabrica-telemetry-postgres`), and two **`Binary`** composition roots (`fabrica-runner`, `fabrica-telemetry-api`), with **`Kit`** reserved for future workspace-free utility primitives.
* `fabrica-core` remains strictly pure and I/O-free (zero transport, database, or Tokio runtime dependencies), exposing optional compile-time metadata features (`openapi` for `utoipa::ToSchema`) and shared port traits (`TelemetryStore`, `GitHubTimelineClient`, and runner/Copilot/observability ports); `fabrica-telemetry` defines `UiAssetSource` so `fabrica-telemetry-api` injects `rust-embed` (`embed-ui`) from the binary composition root.
* Unit and adapter tests live inside each `Implementation` crate using in-memory contract doubles, while cross-implementation integration tests and the shared multi-backend `TelemetryStore` conformance suite (`crates/fabrica-telemetry-api/tests/store_conformance.rs`, exercising SQLite WAL and a live PostgreSQL 16 CI service container) live in `Binary` crate `tests/` directories.
* All workspace crates inherit Rust edition 2024 (`rust-toolchain.toml` `1.100.0`), `[lints] workspace = true`, `unsafe_code = "forbid"`, pedantic Clippy (`-D warnings`), pure-Rust TLS (`rustls`), and both default-feature (`embed-ui`) and `--no-default-features --locked` headless verification modes.

## Context

[ADR 0005](./0005-outer-runner-runtime-packaging-and-adoption.md) Section 3 initially established a two-crate Rust workspace for the outer runner (`fabrica-core` + `fabrica-runner`), with `fabrica-telemetry-api` reserved as a future member. [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md) expanded the workspace with three telemetry library crates (`fabrica-telemetry`, `fabrica-telemetry-sqlite`, `fabrica-telemetry-postgres`) and `fabrica-telemetry-api`. As the runner and observability platform matured across implementation waves, `fabrica-runner`'s responsibilities were decomposed into focused adapter and service crates (`fabrica-git`, `fabrica-github`, `fabrica-observability`, `fabrica-copilot`, `fabrica-agent`), resulting in 11 crates at adoption. The [ADR 0028](./0028-composable-workflow-topologies.md) pilot adds a reusable decomposition planner under the same dependency rules.

During this evolution, [.github/instructions/rust.instructions.md](../../.github/instructions/rust.instructions.md) established binding operational rules for a four-kind crate architecture (`Kit`, `Contract`, `Implementation`, `Binary`). Several structural patterns became load-bearing invariants across the codebase:

* Eliminating sibling `Implementation` edges—even in `[dev-dependencies]`—so every adapter and service compiles and tests cleanly against contract doubles.
* Keeping `fabrica-core` free of I/O and runtime drivers while supporting feature-gated compile-time OpenAPI schema generation (`openapi = ["dep:utoipa"]`, [ADR 0009](./0009-webapp-implementation-architecture.md)).
* Decoupling `rust-embed` asset bundling from `fabrica-telemetry` behind a `UiAssetSource` port trait injected by `fabrica-telemetry-api` so headless CI jobs and `./tools/check --skip-webapp` (when `webapp/dist/index.html` is absent) can build the workspace with `--no-default-features`.
* Hosting multi-implementation integration tests and the shared SQLite/PostgreSQL `TelemetryStore` conformance suite inside `Binary` crate `tests/`.

Without a dedicated ADR, the architectural rationale, alternatives weighed, and complete workspace map remained undocumented—and [ADR 0005](./0005-outer-runner-runtime-packaging-and-adoption.md) Section 3 drifted out of sync with [Cargo.toml](../../Cargo.toml).

## Decisions

### 1. Four-kind crate taxonomy and dependency matrix

Every Cargo workspace member must belong to exactly one of four kinds. Allowed dependencies on other workspace crates are strictly bounded by kind:

| Kind           | Responsibility                                                                        | Allowed workspace dependencies | Cargo target |
|----------------|---------------------------------------------------------------------------------------|--------------------------------|--------------|
| Kit            | Reusable, domain-agnostic utility or runtime primitives                               | None                           | Library only |
| Contract       | Shared domain types, port traits, DTOs, errors, and pure deterministic calculations   | Contract, Kit                  | Library only |
| Implementation | Concrete services, protocol handlers, database/CLI/HTTP adapters, and runtime workers | Contract, Kit                  | Library only |
| Binary         | Executable startup, CLI/env parsing, and composition-root wiring                      | Contract, Kit, Implementation  | Binary only  |

Enforcement invariants:

* **Uniform table scope:** The dependency matrix applies equally to `[dependencies]`, `[dev-dependencies]`, `[build-dependencies]`, and all `[target.'cfg(...)'.*dependencies]` tables.
* **No exceptions or allowlists:** Temporary forbidden edges and dev-dependency bypasses are prohibited; an existing violation never authorizes a new one.
* **No sibling-implementation edges:** When one `Implementation` crate needs behavior owned by another `Implementation` crate, the boundary is defined as a port trait in a `Contract` crate (or in the consuming `Implementation` when the port is purely local to one service, such as `UiAssetSource`), and the concrete provider is constructed and injected by a `Binary` composition root.
* **Binary crates are leaf targets:** `Binary` crates must not expose a `[lib]` target and must never appear in any other crate's dependency tables.
* **Single cohesive responsibility:** Each crate owns one cohesive capability documented in `crates/<crate>/README.md` as its single source of truth.

### 2. Authoritative workspace map

The current workspace members in [Cargo.toml](../../Cargo.toml) are classified as follows (`Kit` currently has no workspace members and is reserved for future domain-agnostic primitives):

| Crate                         | Kind           | Target | Workspace dependencies                                                                                                                      | Cohesive responsibility                                                                                                       |
|-------------------------------|----------------|--------|---------------------------------------------------------------------------------------------------------------------------------------------|-------------------------------------------------------------------------------------------------------------------------------|
| `fabrica-core`                | Contract       | `lib`  | None                                                                                                                                        | Pure domain types, `.fabrica/config.yml`, Backlog parser/patcher, prompt templates, output contracts, redactor, port traits   |
| `fabrica-git`                 | Implementation | `lib`  | `fabrica-core`                                                                                                                              | Ephemeral Git worktrees, per-agent namespacing, owner/PID cattle reaping, `origin/main` reads, post-exit Git invariants       |
| `fabrica-github`              | Implementation | `lib`  | `fabrica-core`                                                                                                                              | Deterministic `gh` CLI wrapper (`ETag`/backoff/`Date`), GitHub App token minting, `init`/`pool` services, backlog lock client |
| `fabrica-observability`       | Implementation | `lib`  | `fabrica-core`                                                                                                                              | Four-layer redacting NDJSON/pretty logger, host profiler, pluggable metrics sinks, HTTP telemetry shipper, live heartbeats    |
| `fabrica-copilot`             | Implementation | `lib`  | `fabrica-core`                                                                                                                              | Non-interactive Copilot CLI harness (`setsid`, timeouts, tool-thrashing, RAII ephemeral dirs, repair pass, log retention)     |
| `fabrica-agent`               | Implementation | `lib`  | `fabrica-core`                                                                                                                              | Deterministic Stages 1–7 Issue Agent polling loop, CONWIP/claim, peer review, PR convergence, merge gates, follow-up/cleanup  |
| `fabrica-stage-decomposition` | Implementation | `lib`  | `fabrica-core`                                                                                                                              | Read-only single-issue split planning, critique and bounded revision                                                          |
| `fabrica-telemetry`           | Implementation | `lib`  | `fabrica-core` (`openapi`)                                                                                                                  | Storage-agnostic idempotent ingestion pipeline, live fleet/baseline projectors, timeline reconciler, Axum HTTP/SSE router     |
| `fabrica-telemetry-sqlite`    | Implementation | `lib`  | `fabrica-core`                                                                                                                              | Embedded SQLite (WAL mode) `TelemetryStore` adapter and forward-only embedded SQLite migrations                               |
| `fabrica-telemetry-postgres`  | Implementation | `lib`  | `fabrica-core`                                                                                                                              | PostgreSQL 16+ `TelemetryStore` adapter (`rustls`), forward-only embedded PostgreSQL migrations, commit-safe SSE watermark    |
| `fabrica-runner`              | Binary         | `bin`  | `fabrica-core`, `fabrica-git`, `fabrica-github`, `fabrica-observability`, `fabrica-copilot`, `fabrica-agent`, `fabrica-stage-decomposition` | `fabrica` CLI entrypoint (`run`, `init`, `doctor`, `render-prompt`, `pool`, `version`), signal setup, runner wiring           |
| `fabrica-telemetry-api`       | Binary         | `bin`  | `fabrica-core`, `fabrica-github`, `fabrica-telemetry`, `fabrica-telemetry-sqlite`, `fabrica-telemetry-postgres`                             | `fabrica-telemetry-api` executable, storage selection, `--migrate-only`, `healthcheck`, `embed-ui` wiring, HTTP listener      |

### 3. Pure `Contract` crate and port-trait composition boundaries

#### I/O-free `fabrica-core` with opt-in compile-time metadata

`crates/fabrica-core` owns shared value types, invariants, errors, deterministic domain calculations, and port trait definitions:

* Domain calculations are synchronous and strictly I/O-free: `fabrica-core` performs no network, database, filesystem, subprocess, or environment I/O, spawns no runtime tasks, and carries no transport, database driver, or Tokio runtime dependencies.
* Async trait signatures (`Send + Sync`) describe service and adapter contracts without implementing I/O.
* Optional compile-time metadata features are permitted when they introduce zero runtime I/O or transport dependencies. Specifically, `fabrica-core` defines `openapi = ["dep:utoipa"]` (disabled by default) so `fabrica-telemetry` can derive `utoipa::ToSchema` for deterministic OpenAPI 3.1.0 emission ([ADR 0009](./0009-webapp-implementation-architecture.md)) without pulling OpenAPI proc-macros into `fabrica-runner` or storage adapters.

#### Composition-root port traits

Cross-crate collaboration flows exclusively through traits wired in `Binary` composition roots:

* **Issue Agent runner (`fabrica-runner`):** Wires `fabrica-git`, `fabrica-github`, `fabrica-observability`, `fabrica-copilot` and `fabrica-stage-decomposition` into `fabrica-agent` through `fabrica-core` port traits (`GitHubAgentPort`, `BacklogPort`, `GitWorkspacePort`, `WorktreeLease`, `StageRunnerPort`, `DecompositionPlanner`, `LocalCheckRunnerPort`, `AgentRuntimePort`, `ReadOnlyCredentialProvider`, `GitPostConditionVerifier`, `OriginMainReader`, `TelemetrySink`, `MetricsSinkPort`, and `HeartbeatStatePort`).
* **Telemetry API (`fabrica-telemetry-api`):** Injects the runtime-selected `TelemetryStore` implementation (`SqliteTelemetryStore` or `PostgresTelemetryStore`) and the `fabrica-github` `GitHubTimelineClient` adapter into `fabrica-telemetry`.
* **Embedded Web UI assets (`UiAssetSource`):** `fabrica-telemetry` defines `UiAssetSource` (in `crates/fabrica-telemetry/src/ui.rs`) for serving static SPA assets with strict CSP/cache headers ([ADR 0008](./0008-observability-web-ui-and-dashboard.md), [ADR 0009](./0009-webapp-implementation-architecture.md)). `fabrica-telemetry-api` owns the optional `embed-ui = ["dep:rust-embed"]` Cargo feature (enabled by default) and injects the concrete `rust-embed` implementation at startup, keeping `fabrica-telemetry` completely decoupled from `rust-embed` and `webapp/dist` build artifacts.

### 4. Composition-root integration and multi-backend conformance testing

Testing responsibilities follow the crate dependency matrix rather than bypassing it:

* **Unit and single-adapter tests live in `Implementation` crates:** Each `Implementation` crate tests its own business logic and adapter behavior using lightweight in-memory contract doubles (or its own single backend, such as `crates/fabrica-telemetry-sqlite/tests/sqlite_store.rs` and `crates/fabrica-telemetry-postgres/tests/postgres_integration.rs`). No `Implementation` crate imports a sibling `Implementation` in `[dev-dependencies]`.
* **Cross-implementation integration tests live in `Binary` `tests/`:** Because `Binary` crates are the authorized composition roots, multi-adapter integration suites reside under `crates/fabrica-runner/tests/` (`cli.rs`, `agent_mvp.rs`, `backlog.rs`, `stage_harness.rs`, `peer_review_convergence.rs`, `pool.rs`) and `crates/fabrica-telemetry-api/tests/` (`api_integration.rs`, `embedded_ui.rs`, `store_conformance.rs`).
* **Shared multi-backend `TelemetryStore` conformance suite:** `crates/fabrica-telemetry-api/tests/store_conformance.rs` executes an identical behavioral contract suite across every `TelemetryStore` method against both `SqliteTelemetryStore` (always executed in SQLite WAL mode) and `PostgresTelemetryStore` (automatically enabled whenever `FABRICA_TEST_POSTGRES_URL` is set). In GitHub Actions ([.github/workflows/ci.yml](../../.github/workflows/ci.yml)), the `rust-test` job provisions a live `postgres:16` service container and exports `FABRICA_TEST_POSTGRES_URL` so SQLite and PostgreSQL behavioral parity—including idempotent `event_id` deduplication, fleet liveness snapshots, timeline projections, and commit-safe SSE `seq` watermarks—is verified continuously on every pull request.

### 5. Workspace-wide safety, lint, TLS, and headless build posture

All workspace crates share a uniform safety and verification baseline declared in [Cargo.toml](../../Cargo.toml) and [rust-toolchain.toml](../../rust-toolchain.toml):

* **Pinned toolchain and edition:** Rust edition 2024 on the pinned toolchain (`1.100.0` with `rustfmt` and `clippy` components), inherited through `version.workspace = true`, `edition.workspace = true`, and `rust-version.workspace = true`.
* **Zero `unsafe` code:** `[workspace.lints.rust] unsafe_code = "forbid"` is inherited by every crate via `[lints] workspace = true`.
* **Pedantic Clippy:** `[workspace.lints.clippy]` enables `all = "warn"` and `pedantic = "warn"` (with explicit, narrowly scoped workspace-level allows for noisy style lints such as `module_name_repetitions` and `too_many_lines`), enforced as hard errors (`-D warnings`) in `./tools/check` and CI.
* **Pure-Rust TLS:** All outbound HTTPS and PostgreSQL TLS connections use `rustls` (`reqwest` with `default-features = false, features = ["json", "rustls-tls"]` and `sqlx-core` with `_tls-rustls-ring-webpki`), avoiding native OpenSSL system library and cross-compilation dependencies.
* **Headless and embedded-UI build modes:** CI's `rust-clippy` and `rust-test` jobs always compile and test the entire workspace with `--no-default-features --locked` (disabling `fabrica-telemetry-api`'s default `embed-ui` feature so they run in parallel without waiting on `webapp/dist`), while CI's `rust-embed-ui` job depends on the `webapp` build artifact and verifies `cargo clippy -p fabrica-telemetry-api --all-targets --locked -- -D warnings` and `cargo test -p fabrica-telemetry-api --locked` with embedded UI assets enabled. Locally, `./tools/check` builds `webapp/dist` first and runs `cargo build/clippy/test --workspace --locked` with default features (`embed-ui`); when invoked with `--skip-webapp` and `webapp/dist/index.html` is absent, it falls back to `--no-default-features --locked` headless mode.

## Alternatives considered

### Retaining ADR 0005's two-crate runner split (`fabrica-core` + `fabrica-runner`)

Keeping all runner side effects (`git`, `gh`, `copilot`, observability/heartbeats, and Stages 1–7 orchestration) inside `fabrica-runner` would minimize the number of `Cargo.toml` manifests. We rejected retaining the two-crate split because placing all concrete adapters and orchestration inside a single binary crate forces full recompilation of unrelated subsystems on every edit, encourages accidental cross-subsystem coupling, and prevents testing `fabrica-agent` or `fabrica-copilot` in isolation against pure contract doubles.

### Consolidating storage adapters behind Cargo features in a single crate

Implementing both SQLite (`rusqlite`) and PostgreSQL (`sqlx-postgres`) inside `crates/fabrica-telemetry` behind `sqlite` and `postgres` Cargo features would reduce crate count by two. We rejected feature-gated storage consolidation because it couples HTTP routing and projection logic to database drivers, increases compile times when iterating on Axum handlers or projectors, weakens compile-time isolation between SQL dialects and embedded migration trees, and makes additive feature unification harder to reason about than two separate `Implementation` crates behind `TelemetryStore`.

### Allowing sibling `Implementation` edges in `[dev-dependencies]`

Permitting `Implementation` crates to depend on sibling `Implementation` crates inside `[dev-dependencies]` would let integration tests live alongside library code. We rejected sibling dev-dependencies because Cargo's dependency graph still compiles those sibling crates during `cargo test -p <crate>`, obscuring whether an adapter truly depends only on `fabrica-core`, inviting cyclic test dependencies, and diluting the discipline of testing each implementation against contract doubles. Hosting multi-implementation suites in `Binary` `tests/` preserves a single, exception-free dependency rule across every dependency table.

### Embedding `rust-embed` directly inside `fabrica-telemetry`

Compiling `rust-embed` directly into `crates/fabrica-telemetry` would remove the `UiAssetSource` trait. We rejected direct embedding because it would force `fabrica-telemetry` (and its unit tests) to carry `embed-ui` feature flags and `webapp/dist` filesystem coupling inside the HTTP library crate rather than isolating static-asset bundling in the `fabrica-telemetry-api` composition root.

## Consequences

### Positive

* **Automated architectural enforcement:** Cargo accepts acyclic dependencies that violate the matrix. Before building, [tools/check](../../tools/check) reads `cargo metadata --no-deps --format-version 1` and validates each member's `[package.metadata.fabrica]` `kind` (`kit`, `contract`, `implementation`, or `binary`), library and binary targets, and all normal, dev, build, and target-specific workspace dependencies. This gate runs even with `--skip-rust`, without crate-specific exceptions.
* **Fast, isolated iteration and incremental builds:** Changes to a single adapter (`fabrica-git`, `fabrica-github`, `fabrica-telemetry-sqlite`, etc.) recompile and test only that crate plus its composition root, maximizing `sccache` hit rates across agent worktrees.
* **Verified SQLite/PostgreSQL parity:** Hosting `store_conformance.rs` in `fabrica-telemetry-api/tests/` guarantees both storage backends satisfy identical `TelemetryStore` semantics against real SQLite WAL and PostgreSQL 16 instances.
* **Clean headless vs. full-stack builds:** Isolating `openapi` on `fabrica-core` and `embed-ui` behind `UiAssetSource` in `fabrica-telemetry-api` keeps headless Rust validation fast and independent of Node.js/Vite artifacts while still validating full embedded-UI packaging in CI.

### Trade-offs and follow-up work

* **Higher manifest and trait boilerplate:** Maintaining multiple crates and explicit port traits introduces more `Cargo.toml` files and trait-wiring code in `fabrica-runner` and `fabrica-telemetry-api` than a flat 2-crate layout.
* **Binary `tests/` visibility:** Because `Binary` crates expose no library target, composition-root integration tests exercise public library APIs and executable behavior rather than private `main.rs` internals; any reusable logic must live in an `Implementation` or `Contract` crate.
* **Keeping workspace documentation aligned:** Adding or reclassifying a workspace crate requires updating `Cargo.toml`, the new crate's `README.md`, `docs/development.md`, and—if architectural boundaries change—an amendment to this ADR.
