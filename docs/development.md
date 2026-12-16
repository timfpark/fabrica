---
title: Fabrica Development Guide
description: Contributor setup, Dev Container environment, Cargo workspace crate architecture, and validation workflow for developing Fabrica
author: Tim Park
ms.date: 2026-12-14
ms.topic: how-to
keywords:
  - development
  - devcontainer
  - cargo workspace
  - contributing
  - validation
estimated_reading_time: 3
---

## Repository and crate layout

| Path                                                                        | Purpose                                                                                                                                                                                                                                                                        |
|-----------------------------------------------------------------------------|--------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| [Cargo.toml](../Cargo.toml)                                                 | Unified 11-crate Rust Cargo workspace (`fabrica-core`, `fabrica-git`, `fabrica-github`, `fabrica-observability`, `fabrica-copilot`, `fabrica-agent`, `fabrica-telemetry`, `fabrica-telemetry-sqlite`, `fabrica-telemetry-postgres`, `fabrica-runner`, `fabrica-telemetry-api`) |
| [crates/fabrica-core/](../crates/fabrica-core/)                             | **Contract** crate (lib): pure, I/O-free config loader, domain types, prompt templates/renderer, output schemas, attempt markers, redactor, telemetry, pool, and agent/Copilot contracts                                                                                       |
| [crates/fabrica-git/](../crates/fabrica-git/)                               | **Implementation** crate (lib): Git worktree lifecycle, per-agent namespacing and stale worktree reaping, `origin/main` reads, post-exit invariant verifier, RAII cleanup guards                                                                                               |
| [crates/fabrica-github/](../crates/fabrica-github/)                         | **Implementation** crate (lib): deterministic `gh` CLI wrapper (`ETag`/backoff/`Date`), per-agent and read-only App token minting, `init`/`pool` services, issue routing, backlog coordinator                                                                                  |
| [crates/fabrica-observability/](../crates/fabrica-observability/)           | **Implementation** crate (lib): four-layer redacting NDJSON/pretty logger, host profiler, pluggable metrics sinks (`none`, `jsonl`, `otlp`), HTTP telemetry shipper, and live heartbeats                                                                                       |
| [crates/fabrica-copilot/](../crates/fabrica-copilot/)                       | **Implementation** crate (lib): non-interactive Copilot CLI harness (`setsid`, timeouts, tool-thrashing, RAII ephemeral dirs, `GH_CONFIG_DIR`, repair pass, log retention)                                                                                                     |
| [crates/fabrica-agent/](../crates/fabrica-agent/)                           | **Implementation** crate (lib): deterministic Stages 1–7 Issue Agent polling loop, CONWIP/claim, peer review, PR convergence, merge/reserved-path gate, follow-up & cleanup                                                                                                    |
| [crates/fabrica-telemetry/](../crates/fabrica-telemetry/)                   | **Implementation** crate (lib): storage-agnostic idempotent telemetry ingestion pipeline, live fleet and rolling baseline projectors, GitHub timeline reconciler, Axum HTTP/SSE router, and `UiAssetSource`/OpenAPI 3.1.0 builder                                              |
| [crates/fabrica-telemetry-sqlite/](../crates/fabrica-telemetry-sqlite/)     | **Implementation** crate (lib): embedded SQLite (WAL) `TelemetryStore` adapter and forward-only Phase 1 schema migrations                                                                                                                                                      |
| [crates/fabrica-telemetry-postgres/](../crates/fabrica-telemetry-postgres/) | **Implementation** crate (lib): PostgreSQL 16+ `TelemetryStore` adapter (`rustls`), embedded forward-only migrations, and commit-safe SSE `seq` watermark                                                                                                                      |
| [crates/fabrica-runner/](../crates/fabrica-runner/)                         | **Binary** crate (bin): `fabrica` CLI (`run`, `init`, `doctor`, `render-prompt`, `pool`, `version`), config composition, signal setup, and startup diagnostics (see [CLI Reference](./cli.md))                                                                                 |
| [crates/fabrica-telemetry-api/](../crates/fabrica-telemetry-api/)           | **Binary** crate (bin): `fabrica-telemetry-api` executable, SQLite/PostgreSQL storage wiring, `--migrate-only`, `healthcheck`, `openapi` generator, `embed-ui` static asset wiring, and HTTP/SSE listener                                                                      |
| [webapp/](../webapp/README.md)                                              | Observability Web UI SPA (React 19, TypeScript 6.0, Vite 8, CSS Modules, OpenAPI-typed client, Oxlint/Prettier/Vitest/Playwright gates) embedded into `fabrica-telemetry-api` at build time                                                                                    |
| [docs/adrs/](../docs/adrs/README.md)                                        | Architecture Decision Records and decision index                                                                                                                                                                                                                               |
| [tools/](../tools/README.md)                                                | Repository provisioning, validation, CLI wrapper, lock helper, and PR scripts                                                                                                                                                                                                  |
| [.github/workflows/](../.github/workflows/ci.yml)                           | GitHub Actions CI workflow validating pull requests and pushes to `main`                                                                                                                                                                                                       |
| [.devcontainer/](../.devcontainer/devcontainer.json)                        | Reproducible development container definition                                                                                                                                                                                                                                  |
| [AGENTS.md](../AGENTS.md)                                                   | Repository map and working conventions for coding agents                                                                                                                                                                                                                       |

## Development container setup

Open this repository in a Dev Container (VS Code Dev Containers, GitHub Codespaces, or the Dev Container CLI) to launch an environment pre-installed with `git`, `gh`, `copilot`, Node.js LTS, the pinned Rust toolchain (`rustfmt`, `clippy`), `sccache`, `jq`, `ripgrep`, and `shellcheck`.

The container configures npm globally via `/etc/npmrc` (`NPM_CONFIG_GLOBALCONFIG=/etc/npmrc`) to use the `https://packagefeedproxy.microsoft.io/npm/` registry proxy during feature installation and across every shell and Node.js version in the container, and sets `RUSTC_WRAPPER=sccache` (`SCCACHE_DIR=/var/cache/sccache`) for fast multi-worktree incremental Rust builds.

Verify the core tools, registry configuration, and local runner wrapper after the container finishes building:

```bash
git --version
gh --version
copilot --version
rustc --version
cargo --version
sccache --version
npm config get registry
./tools/cli version
./tools/cli doctor --log-format pretty
```

`./tools/cli` builds the workspace `fabrica` binary in Cargo release mode (`cargo build --release --package fabrica-runner --bin fabrica`) and `exec`s it directly with forwarded arguments without installing it globally.

## Validating and submitting changes

For interactive contributions, work on a dedicated feature branch and run `./tools/check` before committing. It validates the branch, Conventional Commits, Markdown, ADRs, webapp and locked Rust workspace. Then create a Conventional Commit and pull request, or use `./tools/pr` to automate those steps. [Managed stages](../AGENTS.md#execution-mode) leave publishing to the runner.

```bash
git checkout -b feat/short-description
./tools/check
./tools/pr --all -m "feat: describe your change"
```

On pull requests targeting `main` and pushes to `main`, [CI](../.github/workflows/ci.yml) splits validation: `check` runs `./tools/check --skip-rust --skip-webapp` in parallel with `webapp`, `rust-fmt`, `rust-clippy`, and `rust-test`. Clippy and workspace build/tests run without default features. `rust-embed-ui` and `webapp-e2e` consume the `webapp-dist` artifact to verify embedded serving and run [browser tests](../webapp/README.md#browser-e2e-tests-playwright), respectively. Run the full `./tools/check` locally.

For the authoritative four-kind Rust crate architecture (Kit, Contract, Implementation, and Binary dependency boundaries, 11-crate workspace map, and composition-root testing), see [ADR 0012](./adrs/0012-rust-workspace-crate-architecture-and-testing.md) and [.github/instructions/rust.instructions.md](../.github/instructions/rust.instructions.md). For backlog locking and script usage, see [tools/README.md](../tools/README.md).
