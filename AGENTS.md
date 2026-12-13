---
title: Agent Guide
description: Repository map and operating conventions for GitHub Copilot CLI and coding agents working in Fabrica
author: Tim Park
ms.date: 2026-12-10
ms.topic: reference
keywords:
  - agents
  - repository map
  - conventions
  - github cli
estimated_reading_time: 2
---

## Repository map

| Path                                                                       | Contents                                                                                                                                                                                                                                                              |
|----------------------------------------------------------------------------|-----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| [Cargo.toml](./Cargo.toml)                                                 | Unified Rust Cargo workspace (`fabrica-core`, `fabrica-git`, `fabrica-github`, `fabrica-observability`, `fabrica-copilot`, `fabrica-agent`, `fabrica-telemetry`, `fabrica-telemetry-api`, `fabrica-telemetry-sqlite`, `fabrica-telemetry-postgres`, `fabrica-runner`) |
| [crates/fabrica-core/](./crates/fabrica-core/)                             | **Contract** crate (lib): pure, I/O-free config loader, domain types, prompt templates/renderer, output schemas, attempt markers, redactor, telemetry, agent/Copilot contracts                                                                                        |
| [crates/fabrica-git/](./crates/fabrica-git/)                               | **Implementation** crate (lib): Git worktree lifecycle utilities, `origin/main` config/prompt/guide reads, post-exit Git invariant verifier, RAII cleanup guards                                                                                                      |
| [crates/fabrica-github/](./crates/fabrica-github/)                         | **Implementation** crate (lib): deterministic `gh` CLI wrapper (`ETag`/backoff/`Date`), read-only App token minting/revocation, issue routing, backlog coordinator                                                                                                    |
| [crates/fabrica-observability/](./crates/fabrica-observability/)           | **Implementation** crate (lib): four-layer redacting NDJSON/pretty logger, host profiler, and pluggable metrics sinks (`none`, `jsonl`, `otlp`)                                                                                                                       |
| [crates/fabrica-copilot/](./crates/fabrica-copilot/)                       | **Implementation** crate (lib): non-interactive Copilot CLI harness (`setsid`, timeouts, tool-thrashing, RAII ephemeral dirs, `GH_CONFIG_DIR`, repair pass, log retention)                                                                                            |
| [crates/fabrica-agent/](./crates/fabrica-agent/)                           | **Implementation** crate (lib): deterministic Stages 1–7 Issue Agent polling loop, CONWIP/claim, peer review, PR convergence, merge/reserved-path gate, follow-up & cleanup                                                                                           |
| [crates/fabrica-telemetry/](./crates/fabrica-telemetry/)                   | **Implementation** crate (lib): storage-agnostic idempotent telemetry ingestion pipeline, live fleet liveness projector, and rolling execution baseline projector                                                                                                     |
| [crates/fabrica-telemetry-sqlite/](./crates/fabrica-telemetry-sqlite/)     | **Implementation** crate (lib): embedded SQLite (WAL) `TelemetryStore` adapter and forward-only Phase 1 schema migrations                                                                                                                                             |
| [crates/fabrica-telemetry-postgres/](./crates/fabrica-telemetry-postgres/) | **Implementation** crate (lib): PostgreSQL 16+ `TelemetryStore` adapter (`rustls`), embedded forward-only migrations, and commit-safe SSE `seq` watermark                                                                                                             |
| [crates/fabrica-telemetry-api/](./crates/fabrica-telemetry-api/)           | **Binary** crate (bin): `fabrica-telemetry-api` HTTP server, storage/reconciler composition root, `healthcheck` probe, and deterministic OpenAPI 3.1.0 generator (`openapi.json`)                                                                                     |
| [crates/fabrica-runner/](./crates/fabrica-runner/)                         | **Binary** crate (bin): `fabrica` CLI (`run`, `init`, `doctor`, `render-prompt`, `pool`, `version`), config composition, signal setup, and startup diagnostics                                                                                                        |
| [deploy/](./deploy/)                                                       | Container packaging and onboarding assets (`Dockerfile`, `compose.example.yml`, reference read-only `github-app-manifest.readonly.json`)                                                                                                                              |
| [.fabrica/config.yml](./.fabrica/config.yml)                               | Shared Issue Agent configuration (`version: 1`: models, checks, review/merge gates, limits, locks, OTel)                                                                                                                                                              |
| [docs/](./docs/AGENTS.md)                                                  | Documentation map and operating conventions (`docs/adrs/`, `docs/development.md`, `docs/operations.md`, `docs/previous-work/`)                                                                                                                                        |
| [docs/adrs/](./docs/adrs/README.md)                                        | Architecture Decision Records and index; read `Decision summary` sections before editing                                                                                                                                                                              |
| [tools/](./tools/AGENTS.md)                                                | Inventory and operating conventions for repository scripts (`tools/setup`, `tools/agent-pool`, `tools/cli`, `tools/run-agent`, `tools/check`, `tools/pr`, `tools/backlog-lock`)                                                                                       |
| [.github/ISSUE_TEMPLATE/](./.github/ISSUE_TEMPLATE/)                       | GitHub issue forms defaulting human-filed issues to `needs-triage` per ADR 0002                                                                                                                                                                                       |
| [.github/workflows/](./.github/workflows/ci.yml)                           | GitHub Actions CI (`ci.yml`: `./tools/check --skip-rust`, Rust fmt/clippy/test) and release packaging (`release.yml`: static binaries + multi-arch `ghcr.io` OCI images)                                                                                              |
| [.devcontainer/](./.devcontainer/devcontainer.json)                        | Dev container image and official CLI features (`git`, `gh`, `copilot`, Node.js LTS, Rust + `sccache`)                                                                                                                                                                 |
| [README.md](./README.md)                                                   | Project goals, quickstart, and identity setup                                                                                                                                                                                                                         |
| [AGENTS.md](./AGENTS.md)                                                   | Repository map and working rules for agents                                                                                                                                                                                                                           |

## Operating conventions

### Development workflow

Follow this branch, validation, commit, and pull request workflow for every change:

1. Always implement changes on a dedicated feature branch (never directly on `main`), using a descriptive name such as `feat/<short-description>`, `fix/<short-description>`, or `issue/<n>-<slug>`.
2. Run `./tools/check` to confirm branch, Conventional Commit, and repository validation checks pass before committing or opening a pull request.
3. Once checks are clean, create a Conventional Commit (for example, `feat(tools): add pull request helper`) and open a pull request targeting `main`.
4. Use `./tools/pr` to automate steps 2 and 3 (run `./tools/check`, create a Conventional Commit, push the branch, and open a pull request via `gh`), or preview the steps with `./tools/pr --dry-run`.

Pull requests targeting `main` and pushes to `main` automatically run `./tools/check` through [.github/workflows/ci.yml](./.github/workflows/ci.yml). Inspect failed CI job logs with `gh run view --log-failed`.

See [tools/AGENTS.md](./tools/AGENTS.md) for the full script inventory and usage conventions.

### Architecture decisions

Read the `Decision summary` of applicable records in [docs/adrs/](./docs/adrs/README.md) before changing governed subsystems. Record consequential architectural choices in a new numbered ADR under `docs/adrs/` and add it to the index table in [docs/adrs/README.md](./docs/adrs/README.md).

### GitHub interactions

Use the `gh` CLI for all repository interactions, including creating or commenting on issues, opening and reviewing pull requests, and inspecting GitHub Actions runs and logs.

* Keep repository authentication (`GH_TOKEN` or active `gh` profile) decoupled from GitHub Copilot CLI credentials.
* Do not assume an agent can approve its own pull request; follow per-role identity boundaries for authoring and reviewing changes.
* Never commit tokens, credentials, or environment-specific secrets.

### Backlog protocol

Fabrica tracks work in GitHub Issues using a central Backlog Issue paired with individual work-item issues (see [ADR 0001](./docs/adrs/0001-monorepo-structure.md) and [ADR 0002](./docs/adrs/0002-issue-agent-lifecycle.md)):

* Read the central Backlog Issue (discovered via `.fabrica/config.yml` or the `fabrica:backlog` label) via `gh issue view` to inspect priority order, owners, and prerequisites.
* Claim individual work-item issues via assignee and verify sole ownership before editing the central Backlog Issue.
* Guard every edit to the central Backlog Issue with the atomic `refs/fabrica/locks/backlog` lease, surgical row patching, and post-write verification per [ADR 0002](./docs/adrs/0002-issue-agent-lifecycle.md) and [ADR 0004](./docs/adrs/0004-backlog-schema-parser-and-lock-protocol.md).
* Use `./tools/backlog-lock` (`acquire`, `verify`, `release`, `status`, or `exec`) for deterministic locking and unlocking around Backlog Issue updates. When editing `timfpark/fabrica`'s Backlog Issue interactively (or when `GH_TOKEN` lacks `Issues: write`), pass `--gh-user timfpark` (or set `FABRICA_BACKLOG_GH_USER=timfpark`) so `tools/backlog-lock` authenticates through the `timfpark` `gh` keyring profile.
* File newly discovered follow-up stories as individual issues labeled `needs-triage` and assigned to a human rather than inserting un-triaged items directly into the prioritized Backlog Issue table.
