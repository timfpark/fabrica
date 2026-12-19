---
title: "ADR 0005: Outer Runner Runtime, Packaging, and Downstream Repository Adoption"
description: Defines the Rust Cargo workspace runtime stack, dual static CLI and OCI container packaging, monorepo layout, devcontainer and proxy updates, startup health checks, and multi-agent execution topology for Fabrica
author: Tim Park
ms.date: 2026-12-13
ms.topic: concept
subsystems:
  - repo
  - agent
  - devcontainer
keywords:
  - adr
  - rust
  - cargo workspace
  - packaging
  - container image
  - downstream adoption
  - devcontainer
  - multi-agent topology
estimated_reading_time: 14
---

## Decision summary

* Status: Accepted (2026-12-10); amended 2026-12-11 by [ADR 0006](./0006-github-app-agent-identities.md) (per-agent GitHub App identities and `fabrica pool` provisioning, with `tools/agent-pool` delegated on 2026-12-12); amended 2026-12-11 by [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md) (adds `crates/fabrica-telemetry`, `crates/fabrica-telemetry-sqlite`, and `crates/fabrica-telemetry-postgres`); amended 2026-12-11 by [ADR 0008](./0008-observability-web-ui-and-dashboard.md) (adds `ghcr.io/<owner>/fabrica-telemetry-api` container packaging); amended 2026-12-12 by [ADR 0009](./0009-webapp-implementation-architecture.md) (expands `.devcontainer/` Node.js LTS to also build and test `webapp/`); amended 2026-12-12 to codify worktree-as-cattle per-agent namespacing, untracked owner/PID metadata, and fail-safe PID-checked reaping of dead/orphaned Fabrica worktrees; amended 2026-12-12 to classify same-agent, same-PID, different-`run_id` worktree metadata as `dead_pid` during cattle reaping; amended 2026-12-13 by [ADR 0012](./0012-rust-workspace-crate-architecture-and-testing.md) (reconciles Section 3 monorepo crate layout and boundary rules with the 11-crate four-kind workspace); amended 2026-12-13 by [ADR 0013](./0013-runner-process-lifecycle-singleton-locking-and-supervision.md) (codifies same-host and cross-host `(repo, agent)` singleton leases, canonical exit codes, phase-boundary self-updating, and `tools/run-agent` local supervision); amended 2026-12-13 to generalize default-branch handling (`origin/<default>`, `origin/HEAD` auto-detection with `main` fallback, and independent default-branch tracking for `--update-repo-dir`); amended 2026-12-15 by [ADR 0021](./0021-server-enforced-governance-rulesets-and-scoped-codeowners.md) (extends `fabrica init` with opt-in scoped `.github/CODEOWNERS` scaffolding and Repository Ruleset recipe/provisioning flags, and extends `fabrica doctor` with always-enforced, tier-aware `codeowners_parity` and `rulesets_audit` checks); amended 2026-12-19 by [ADR 0036](./0036-repository-provisioning.md) (retire the standalone shell bootstrap).
* Subsystems: `repo`, `agent`, `devcontainer`
* [ADR 0013](./0013-runner-process-lifecycle-singleton-locking-and-supervision.md) Option A isolates cross-host `(repo, agent)` ownership behind `fabrica-core::runner_lease::RunnerLease`. The GitHub adapter uses `refs/fabrica/locks/runner/<sanitized-agent>-<fnv1a32>` without requiring a database. A future [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md) Phase 2 ledger can implement the same port.
* Fabrica implements the deterministic outer Issue Agent runner in **Rust** inside a unified Cargo workspace (`Cargo.toml`, `rust-toolchain.toml`, `crates/fabrica-core`, `crates/fabrica-runner`), positioning shared domain, configuration, and telemetry schemas (`fabrica-core`) for compile-time reuse with the planned Rust telemetry API service (Issues #19 and #22) while giving the runner a single static binary, exhaustive state-machine typing, type-enforced secret redaction, and RAII cleanup of ephemeral credential directories.
* Fabrica distributes two complementary runtime artifacts on every SemVer release: (1) cross-platform static `fabrica` CLI binaries (`linux-x86_64`, `linux-aarch64`, `darwin-arm64`, `darwin-x86_64`) on GitHub Releases with SHA-256 checksums and build provenance attestations for local development, `fabrica init`, and `fabrica doctor`, and (2) multi-arch OCI container images (`ghcr.io/<owner>/fabrica-agent:<semver>`, `linux/amd64` and `linux/arm64`) bundling `git`, `gh`, `copilot`, and `/usr/local/bin/fabrica`. Adopting repositories keep a minimal declarative footprint on their default branch (`.fabrica/config.yml`, optional `.fabrica/prompts/`, issue templates, and labels) and can layer project toolchains either `FROM fabrica-agent` or via `COPY --from=fabrica-agent /usr/local/bin/fabrica`. All runner crates (`fabrica-git`, `fabrica-runner`, `fabrica-agent`, `fabrica-core`) parameterize remote-base operations on the resolved default branch (GitHub API `default_branch` / local `origin/HEAD` auto-detection, falling back to `main`) and track `--update-repo-dir` against its own default branch independently.
* On startup (and via `fabrica doctor`), the runner enforces deterministic preflight checks verifying `git`, `gh`, and `copilot` presence, minimum compatible versions and required non-interactive CLI flags, `GH_TOKEN` identity decoupled from Copilot CLI credentials, and read-only GitHub App or fine-grained token validity per [ADR 0003](./0003-stage-prompts-contracts-observability.md).
* `.devcontainer/` retains Node.js LTS and `/etc/npmrc` (`https://packagefeedproxy.microsoft.io/npm/`) for Markdown linting while adding the pinned Rust toolchain (`rustfmt`, `clippy`), `sccache` (`RUSTC_WRAPPER=sccache`) for fast multi-worktree incremental builds without `target/` lock contention, pure-Rust TLS (`rustls`) to avoid OpenSSL cross-compilation friction, and optional credential-free Cargo registry proxy configuration.
* Multi-agent production pools run **one container per agent identity** (each with its own `GH_TOKEN`, decoupled Copilot credentials, isolated worktree volume, and optional egress controls), orchestrated locally with Docker Compose or Podman for small teams (2–5 agents) and portable unchanged to Kubernetes, Azure Container Apps, ECS, or dedicated VMs, while host/devcontainer `fabrica run` serves single-agent development and debugging. Across all topologies, ephemeral worktrees are treated as disposable cattle namespaced per agent under `<worktree_base>/<sanitized-agent-login>/`, tracked via untracked owner/PID metadata under `<git-common-dir>/fabrica-worktrees/`, and reaped fail-safely on startup and before worktree setup while preserving live sibling-agent and unmanaged human worktrees.

## Context

[ADR 0001](./0001-monorepo-structure.md) intentionally deferred choosing an application runtime stack, packaging format, and downstream adoption model until the concrete orchestration requirements were settled. [ADR 0002](./0002-issue-agent-lifecycle.md), [ADR 0003](./0003-stage-prompts-contracts-observability.md), and [ADR 0004](./0004-backlog-schema-parser-and-lock-protocol.md) now define the full operational surface of the outer runner:

* Long-running deterministic seven-stage polling and worktree orchestration over `git`, `gh`, and non-interactive `copilot` CLI subprocesses with POSIX process-group timeouts and tool-thrashing termination.
* Strict security boundaries: four-layer credential redaction across logs and GitHub comments, ephemeral mode-`0700` `GH_CONFIG_DIR` lifecycle management, read-only GitHub App token minting and revocation, and unattended sandboxing/network isolation.
* Line-and-cell surgical Markdown patching, three-color prerequisite cycle detection, and Git-ref lease locking anchored to HTTP `Date` headers.
* Over 25 versioned NDJSON telemetry event schemas (`telemetry_schema_version: 1`) designed for ingestion into a planned Rust telemetry API service and software factory database (Issues #19 and #22).
* Self-hosting development: Fabrica's own Issue Agents will build and review changes to Fabrica itself (Issues #8–#13) inside ephemeral Git worktrees, running `./tools/check` as a pre-push local gate.

Choosing the runtime stack, packaging artifacts, monorepo layout, devcontainer additions, and multi-agent deployment topology now unblocks `.fabrica/config.yml` finalization (Issue #2) and the initial runner scaffold (Issue #8).

## Decisions

### 1. Outer runner implementation language and runtime stack

Fabrica implements the outer Issue Agent runner in **Rust** using the stable toolchain (Rust 2024 edition) pinned via a repository root `rust-toolchain.toml`.

Five architectural factors drive this choice:

* **Single unified toolchain with the planned Rust telemetry API service:** Because Fabrica plans to introduce a Rust telemetry API service to collect, store, and serve runner telemetry (Issues #19 and #22), implementing the outer runner in Rust allows both components to share a single Cargo workspace and library crate (`crates/fabrica-core`). Telemetry event structs, `.fabrica/config.yml` types, stage identifiers, and outcome enums are verified at compile time across producer and consumer, eliminating polyglot schema drift and avoiding dual application stacks in `.devcontainer/`, CI, and release pipelines.
* **Zero-runtime host portability for polyglot adopting repositories:** Downstream repositories adopting Fabrica span many ecosystems (Python, C#, Go, TypeScript, Java, Rust). Compiling the runner to a single static binary lets teams install `fabrica` directly on developer hosts or copy `/usr/local/bin/fabrica` into an adopting repository's existing toolchain image without injecting a Node.js or Python runtime alongside it.
* **Compile-time safety for unattended orchestration:** Exhaustive algebraic enums model the seven-stage state machine, readiness verdicts, CI failure classifications, and exit outcomes so invalid transitions fail compilation. Dedicated redacting wrapper types (for example `SecretString` with redacted `Debug` and no `Display`) enforce [ADR 0003](./0003-stage-prompts-contracts-observability.md)'s credential hygiene at the type level, and RAII `Drop` guards ensure ephemeral `0700` `GH_CONFIG_DIR` directories, worktrees, and subprocess process groups are torn down deterministically on panic or cancellation.
* **Strict deterministic shift-left gates for self-hosted Issue Agents:** `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, and `cargo test --workspace` catch unused states, unhandled error paths, and concurrency bugs locally inside Stage 3 and Stage 5 before consuming CI minutes or Stage 4 peer review tokens.
* **Lean dependency and TLS posture:** The runner relies on a deliberately small, well-maintained dependency set (`tokio` for async subprocess/stream orchestration and timers, `clap` for CLI flags, `serde` and `serde_json` for JSON/JSONL contracts, an actively maintained `serde`-compatible YAML parser, `regex`, `globset`, `time`/`chrono`, `uuid`, and `rustls` for any direct HTTPS calls such as GitHub App JWT/token minting or OTLP export). Using pure-Rust TLS (`rustls`) avoids native OpenSSL cross-compilation and dynamic-linking issues across Linux and macOS release targets, while avoiding heavy proc-macro frameworks keeps incremental compilation fast.

#### Startup health check and CLI version gating

Because `fabrica` orchestrates external `git`, `gh`, and `copilot` binaries (and relies on specific non-interactive Copilot CLI flags defined in [ADR 0003](./0003-stage-prompts-contracts-observability.md)), the runner executes a deterministic startup health check before entering Stage 1 (also invocable standalone via `fabrica doctor`):

1. **Tool presence and minimum version verification:** Resolve `git`, `gh`, and `copilot` on `PATH`, parse their version strings, and fail fast with a `fatal_config_error` diagnostic if any binary is missing or below the runner's compiled minimum supported versions (baseline: `git >= 2.38`, `gh >= 2.50`, `copilot >= 1.0.0`).
2. **Empirical Copilot CLI capability probe:** Run `copilot --help` once at startup and confirm required non-interactive flags (`--output-format`, `--usage-output-file`, `--disable-builtin-mcps`, `--add-dir`, `--no-custom-instructions`, `--allow-tool`, `--deny-tool`, `--secret-env-vars`, `--sync-session`, and `--sandbox` when `copilot.sandbox: true`) are supported by the installed `copilot` binary rather than failing mid-stage during implementation or review.
3. **Identity and credential boundary check:** Verify `GH_TOKEN` resolves a valid GitHub actor (`gh api user`), confirm Copilot CLI authentication is present and distinct from `GH_TOKEN`, verify `COPILOT_HOME/settings.json` disables `sandbox.auth.gh` and `sandbox.auth.git` when applicable, and—when a read-only GitHub credential is configured—reject classic (`ghp_`) or OAuth (`gho_`) tokens and verify minted App installation tokens hold strictly read-only permissions per [ADR 0003](./0003-stage-prompts-contracts-observability.md).
4. **Configuration compatibility check:** Validate `.fabrica/config.yml` `version: 1` (failing fast on unsupported major versions) and verify the running `fabrica` binary satisfies optional `runner.min_version` if declared by the adopting repository.

### 2. Packaging and downstream repository adoption model

Fabrica ships two versioned runtime artifacts from every tagged release (`vX.Y.Z`) alongside a minimal declarative contract in adopting repositories.

#### Published runtime artifacts

| Artifact                | Publication target                                          | Target platforms / architectures                                 | Primary use case                                                                        |
|-------------------------|-------------------------------------------------------------|------------------------------------------------------------------|-----------------------------------------------------------------------------------------|
| Static `fabrica` binary | GitHub Releases (`.tar.gz` + `.sha256` + provenance)        | `linux-x86_64`, `linux-aarch64`, `darwin-arm64`, `darwin-x86_64` | Local dev, `fabrica init`, `fabrica doctor`, host runs, `gh` extension wrapper          |
| `fabrica-agent` OCI     | GitHub Container Registry (`ghcr.io/<owner>/fabrica-agent`) | `linux/amd64`, `linux/arm64`                                     | Unattended single- or multi-agent container pools and downstream `FROM` / `COPY --from` |

OCI image design rules:

* Built via a multi-stage `Dockerfile`: a Rust builder stage compiles the release binary (`cargo build --release --locked`), and a lean runtime stage based on Ubuntu 24.04 (matching `.devcontainer/`) installs only `git`, `gh`, `copilot`, `ca-certificates`, and core shell utilities, then copies `/usr/local/bin/fabrica` and runs as a non-root user (`fabrica`). No Rust toolchain, source code, tokens, or credentials exist in the runtime image.
* Published with exact SemVer tags (`vX.Y.Z`), moving minor/major tags (`vX.Y`, `vX`), and immutable SHA-256 digests (`@sha256:...`). Adopting teams pin exact SemVer tags or digests in pool manifests and upgrade explicitly via pull request.
* Adopting repositories whose `checks.local_command` needs language toolchains (such as .NET, Python, Go, Java, Node.js, or Rust) have two clean integration paths:
  * **Extend the base image:** `FROM ghcr.io/<owner>/fabrica-agent:v1.0.0` and install the project's build/test SDKs.
  * **Embed the static binary into an existing project image:** `COPY --from=ghcr.io/<owner>/fabrica-agent:v1.0.0 /usr/local/bin/fabrica /usr/local/bin/fabrica` into the repository's existing devcontainer or CI container (alongside `git`, `gh`, and `copilot`).

#### CLI surface and repository bootstrap

The `fabrica` binary exposes a focused subcommand interface:

| Command           | Purpose                                                                                                                                                                                |
|-------------------|----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| `fabrica run`     | Start the deterministic seven-stage Issue Agent loop against the resolved target repository (supports `--once` for single-cycle smoke tests)                                           |
| `fabrica onboard` | Guide setup and upgrades using the GitHub default branch, with confirmation before writes                                                                                              |
| `fabrica init`    | Idempotently provision ADR 0002 labels, the configured backlog, `.github/ISSUE_TEMPLATE/`, and starter `.fabrica/config.yml` (supports `--dry-run`)                                    |
| `fabrica doctor`  | Execute startup health checks (`git`/`gh`/`copilot` versions and flags, auth decoupling, config validation, Backlog Issue discovery) without mutating GitHub                           |
| `fabrica pool`    | Manage per-agent GitHub App identity pools and the shared read-only context App (`roster`, `provision`, `status`, `mint`, `env`) per [ADR 0006](./0006-github-app-agent-identities.md) |
| `fabrica version` | Print SemVer, commit SHA, target triple, and supported `.fabrica/config.yml` / telemetry schema versions                                                                               |

Use `fabrica onboard` for guided setup and upgrades or `fabrica init --dry-run` for a noninteractive preview of GitHub and local file changes. Without an installed binary, use [tools/cli](../../tools/README.md#repository-provisioning) from a Fabrica checkout. There is no separate shell provisioning implementation.

`fabrica pool` is the canonical operator entrypoint for managing GitHub App identity pools per [ADR 0006](./0006-github-app-agent-identities.md), with [tools/agent-pool](../../tools/agent-pool) retained as a deprecated wrapper delegating to `fabrica pool`.

#### Downstream repository footprint and read-only GitHub App onboarding

Adopting repositories never vendor Fabrica source code and do not run Issue Agents inside GitHub Actions workflows. A downstream repository opts into Fabrica by committing four lightweight surfaces on its default branch (resolved from GitHub's repository `default_branch` or local `origin/HEAD`, falling back to `main`):

1. `.fabrica/config.yml` (`version: 1`) declaring target repo defaults, models, `checks.local_command`, review/merge policies, and optional `runner.min_version`.
2. Optional `.fabrica/prompts/<stage>.append.md` (or replace overrides) on `origin/<default>` per [ADR 0003](./0003-stage-prompts-contracts-observability.md).
3. `.github/ISSUE_TEMPLATE/` templates defaulting new human issues to `needs-triage`, plus the ADR 0002 labels and, for the Issue backend, a pinned central Backlog Issue.
4. Repository `AGENTS.md` (and optional subdirectory guides) plus a deterministic local validation script referenced by `checks.local_command`.

For live read-only `gh` access inside Copilot CLI stages ([ADR 0003](./0003-stage-prompts-contracts-observability.md)), adopting organizations register **one shared read-only GitHub App** (or per-repository fine-grained PAT fallback):

* Configure the GitHub App exclusively with read-only repository permissions (`metadata: read`, `contents: read`, `issues: read`, `pull_requests: read`, `actions: read`, `checks: read`) and zero write/admin permissions, with webhooks disabled.
* Install the App on participating repositories and distribute its App ID (`FABRICA_GITHUB_READ_APP_ID`) and private key file (mounted read-only at `FABRICA_GITHUB_READ_APP_KEY_FILE`, mode `0400`) to agent containers at runtime—never inside `.fabrica/config.yml` or container images.
* Fabrica ships a reference GitHub App manifest JSON alongside onboarding documentation so organizations can register a compliant read-only App deterministically without clicking through permission checkboxes manually.

#### Role of GitHub Actions and Copilot customization bundles

* **GitHub Actions:** Remains the CI verification surface for pull requests and pushes to the default branch (and release automation for Fabrica itself), not the Issue Agent polling runtime. Reusable GitHub Actions workflows may be offered later as optional helpers (for example, PR check or telemetry-reporting workflows), but adopting repositories never require custom Actions workflows to run Issue Agents.
* **Copilot customization bundles / plugins:** Built-in stage prompt templates are embedded directly inside the `fabrica` binary (overridable via `.fabrica/prompts/` on `origin/<default>` per [ADR 0003](./0003-stage-prompts-contracts-observability.md)). Interactive IDE Copilot skills or plugin bundles remain an optional future companion for human developers triaging backlogs, independent of the autonomous runner binary.

#### Optional `.fabrica/config.yml` (`version: 1`) addition

```yaml
# Optional extension to .fabrica/config.yml (version: 1)
runner:
  min_version: null # Optional SemVer floor (e.g., "0.2.0"); startup fails fast if the runner binary is older
```

### 3. Monorepo subsystem layout

Per [ADR 0001](./0001-monorepo-structure.md), new subsystem directories are introduced alongside the ADRs and implementation issues that govern them. The monorepo uses a unified 11-crate Cargo workspace governed by the four-kind crate architecture (`Kit`, `Contract`, `Implementation`, `Binary`) codified in [ADR 0012](./0012-rust-workspace-crate-architecture-and-testing.md), while keeping `webapp/`, `deploy/`, `docs/`, `tools/`, `.devcontainer/`, and `.github/` cleanly separated:

```text
fabrica/
├── Cargo.toml                      # Workspace root (resolver = "2", 11 members, shared deps & lints)
├── Cargo.lock                      # Committed lockfile for reproducible builds
├── rust-toolchain.toml             # Pinned stable Rust toolchain + rustfmt + clippy
├── crates/
│   ├── fabrica-core/               # Contract (lib): pure, I/O-free config, backlog parser/patcher,
│   │                               #   prompt/output contracts, telemetry events, redactor, port traits
│   ├── fabrica-git/                # Implementation (lib): Git worktrees, cattle reaping, origin/<default> reads
│   ├── fabrica-github/             # Implementation (lib): gh CLI wrapper, App token minting, backlog lock
│   ├── fabrica-observability/      # Implementation (lib): redacting logger, metrics sinks, HTTP shipper, heartbeats
│   ├── fabrica-copilot/            # Implementation (lib): non-interactive Copilot CLI harness & repair pass
│   ├── fabrica-agent/              # Implementation (lib): deterministic Stages 1–7 Issue Agent state machine
│   ├── fabrica-telemetry/          # Implementation (lib, ADR 0007): ingestion, fleet/baseline projectors, HTTP/SSE
│   ├── fabrica-telemetry-sqlite/   # Implementation (lib, ADR 0007): SQLite (WAL) TelemetryStore adapter
│   ├── fabrica-telemetry-postgres/ # Implementation (lib, ADR 0007): PostgreSQL 16+ TelemetryStore adapter
│   ├── fabrica-runner/             # Binary (bin): `fabrica` CLI startup & composition root
│   └── fabrica-telemetry-api/      # Binary (bin, ADR 0007): `fabrica-telemetry-api` startup & composition root
├── webapp/                         # Observability Web UI SPA (React/TypeScript/Vite, ADR 0008 & ADR 0009)
├── deploy/                         # Container packaging (`Dockerfile`, `compose.example.yml`, App manifest)
├── docs/                           # Architecture Decision Records, CLI/dev/ops guides, prior-art references
├── tools/                          # Repo-local scripts (`cli`, `run-agent`, `check`, `pr`)
├── .devcontainer/                  # Contributor and agent development container
└── .github/                        # CI workflows, release workflows, instructions, issue templates
```

Boundary rules across the workspace (see [ADR 0012](./0012-rust-workspace-crate-architecture-and-testing.md) for the authoritative dependency matrix and testing boundaries):

* `crates/fabrica-core` (**Contract**, lib) contains **pure, I/O-free** domain logic, serializable contracts, and port traits (with optional compile-time `openapi` feature for `utoipa::ToSchema`). Because it has no subprocess, transport, database, or Tokio runtime dependencies, every `Implementation` and `Binary` crate depends on it directly with fast unit tests and zero schema duplication.
* The eight **Implementation** library crates (`fabrica-git`, `fabrica-github`, `fabrica-observability`, `fabrica-copilot`, `fabrica-agent`, `fabrica-telemetry`, `fabrica-telemetry-sqlite`, `fabrica-telemetry-postgres`) own all concrete side effects, adapters, services, and storage queries. They depend only on `fabrica-core` (never on sibling implementations, including in `dev-dependencies`) and unit-test against contract doubles.
* The two **Binary** crates (`fabrica-runner` and `fabrica-telemetry-api`) are thin startup and composition roots that wire concrete implementations into port traits and host cross-implementation integration and multi-backend `TelemetryStore` conformance tests under `tests/`.
* `./tools/check` remains the single canonical local verification entrypoint (`checks.local_command: ./tools/check`), building `webapp/dist` and enforcing `cargo fmt --all -- --check`, `cargo build --workspace --locked`, `cargo clippy --workspace --all-targets --locked -- -D warnings`, and `cargo test --workspace --locked` alongside Git branch, Conventional Commit, Markdown, and webapp checks (falling back to `--no-default-features --locked` headless mode when `--skip-webapp` is passed and `webapp/dist/index.html` is absent); `.github/workflows/ci.yml` runs parallel headless Rust build/clippy/test jobs (including a live PostgreSQL 16 service container) and a separate `rust-embed-ui` job cached via `Swatinem/rust-cache`.

### 4. Devcontainer updates and registry proxy compatibility

When Issue #8 introduces the Cargo workspace, `.devcontainer/` is updated incrementally while preserving every existing guarantee from [ADR 0001](./0001-monorepo-structure.md):

* **Retain existing baseline:** Keep `mcr.microsoft.com/devcontainers/base:ubuntu-24.04`, `git`, `gh`, `copilot`, Node.js LTS (used by `markdownlint-cli2` in `./tools/check`), `jq`, `ripgrep`, `shellcheck`, and `/etc/npmrc` (`NPM_CONFIG_GLOBALCONFIG=/etc/npmrc` -> `https://packagefeedproxy.microsoft.io/npm/`).
* **Add Rust toolchain and fast-build caching:**
  * Install the Rust toolchain via `ghcr.io/devcontainers/features/rust:1` (matching `rust-toolchain.toml` with `rustfmt` and `clippy` components) and add VS Code extensions `rust-lang.rust-analyzer` and `tamasfe.even-better-toml`.
  * Install `sccache` and set `ENV RUSTC_WRAPPER=sccache` and `ENV SCCACHE_DIR=/var/cache/sccache` (writable by the `vscode` user). Because autonomous Issue Agents spin up fresh Git worktrees for Stages 3, 4, and 5, `sccache` lets every worktree reuse compiled crate artifacts without sharing a mutable `CARGO_TARGET_DIR` (which would cause Cargo file-lock contention between concurrent agents).
  * Prefer pure-Rust TLS (`rustls`) across workspace crates so `.devcontainer/Dockerfile` does not need native `libssl-dev` or platform-specific C toolchains for standard builds.
* **Preserve organizational registry proxy compatibility:**
  * Never commit credentials, tokens, or secret build arguments into `.devcontainer/Dockerfile` or `devcontainer.json`.
  * Keep Cargo's sparse registry protocol enabled (`CARGO_REGISTRIES_CRATES_IO_PROTOCOL=sparse`, default in modern Cargo) for minimal index traffic behind proxies.
  * Mirror the `/etc/npmrc` pattern for Cargo: support an optional global Cargo configuration (`/etc/cargo/config.toml` or `CARGO_HOME/config.toml`) where organizational environments requiring a crates.io feed proxy can configure `[source.crates-io] replace-with` using a proxy URL only (zero credentials), while standard open-internet contributors work out of the box with no extra setup.

### 5. Multi-agent execution topology

All deployment topologies run the identical `fabrica` binary against GitHub using per-agent `GH_TOKEN` identities, decoupled Copilot credentials, and `refs/fabrica/locks/backlog` coordination.

#### Supported deployment tiers

| Tier                    | Execution model                                     | Recommended pool size | Isolation boundary                                                                                  |
|-------------------------|-----------------------------------------------------|-----------------------|-----------------------------------------------------------------------------------------------------|
| Local development       | Direct `fabrica run` on host or in `.devcontainer/` | 1 agent               | OS process + `copilot.sandbox: true` + dedicated `--workdir` outside trusted folders                |
| Local / small-team pool | One container per agent via Docker Compose / Podman | 2–5 agents            | Per-agent container filesystem, non-root user, isolated worktree volume, optional egress network    |
| Hosted / cloud pool     | One container replica per agent (K8s, ACA, ECS, VM) | 2–10+ agents          | Pod/container isolation, platform secret store, `NetworkPolicy` / egress proxy, central log forward |

#### Per-agent container runtime contract

In multi-agent pools, each container instance represents **exactly one GitHub actor identity** (for example `agent-adam`, `agent-betty`, `agent-charlie`):

```text
+-------------------------------------------------------------------+
| Agent Container (e.g. agent-adam)                                 |
|  Image: ghcr.io/<owner>/fabrica-agent:vX.Y.Z (or repo derivative) |
|  Env:   GH_TOKEN=<adam-token>                                     |
|         COPILOT_GITHUB_TOKEN=<copilot-token> (or COPILOT_HOME)    |
|         FABRICA_REPO=<owner/repo>                                 |
|         FABRICA_GITHUB_READ_APP_ID=<app-id>                       |
|         FABRICA_GITHUB_READ_APP_KEY_FILE=/run/secrets/ro-app.pem  |
|  Vols:  /work (ephemeral per-container worktree & cache dir)      |
|         /run/secrets/ro-app.pem (read-only, mode 0400)            |
|  Out:   stderr -> NDJSON structured logs (telemetry v1)           |
+-------------------------------------------------------------------+
```

Operational invariants for multi-agent pools:

* **Strict 1:1 container-to-identity isolation:** Never share a mutable worktree directory, `GH_CONFIG_DIR`, or writable `HOME` volume between sibling agent containers. Each container owns its own `/work` volume so a mutating Stage 3 or Stage 5b build cannot poison another agent's checkout or credentials.
* **Pool sizing and peer-review liveness:** A minimum of **2 distinct agent identities** is required for autonomous Stage 4 peer review (because GitHub forbids self-approval). Recommended starter pools run **3–5 agent identities** paired with `limits.max_active_backlog_items: 3` ([ADR 0002](./0002-issue-agent-lifecycle.md)) so agents waiting on CI or review stay available for Tier 2 peer reviews without causing merge-conflict storms.
* **Cross-model diversity:** Operators can configure distinct models per stage in `.fabrica/config.yml` (such as `models.implementation` vs `models.review`) or override per container via `FABRICA_MODEL_<STAGE>` so authoring and reviewing use independent model families.
* **Network egress and resource controls:** Unattended containers should enforce memory, CPU, and PID limits and restrict outbound network egress to GitHub APIs, GitHub Copilot APIs, and approved package feeds (blocking cloud metadata endpoints such as `169.254.169.254` and internal corporate services). When a container runtime cannot support Copilot CLI's nested `--sandbox`, set `copilot.sandbox: false` explicitly and rely on the container's filesystem, user, and egress isolation per [ADR 0003](./0003-stage-prompts-contracts-observability.md).
* **Graceful shutdown and crash recovery:** On `SIGTERM` or `SIGINT`, `fabrica run` stops polling, terminates any active child `copilot` process group cleanly (`SIGTERM`, 15-second grace, then `SIGKILL`), releases `refs/fabrica/locks/backlog` if currently held, and exits. Because all durable workflow state and retry counters live in GitHub (issues, assignees, PRs, reviews, and `fabrica:attempt` comments), restarted containers resume automatically in Stage 1 Tier 1.
* **Default-branch parameterization and independent `--update-repo-dir` tracking:** Across all deployment tiers, `fabrica-git`, `fabrica-runner`, `fabrica-agent`, and `fabrica-core` parameterize config/prompt reads, worktree base creation, and PR base/sync operations on the target repository's resolved default branch (GitHub API `default_branch` when online, falling back to local `refs/remotes/origin/HEAD` auto-detection and finally `main`). When phase-boundary self-updating ([ADR 0013](./0013-runner-process-lifecycle-singleton-locking-and-supervision.md)) is configured with a distinct `--update-repo-dir` checkout (for example, monitoring a Fabrica source checkout while targeting a downstream repository whose default branch is `master` or `trunk`), the runner resolves and tracks the update checkout's own default branch via its `origin/HEAD` (falling back to `main`) independently of the target repository's default branch.

#### Worktree-as-cattle isolation, owner metadata, and fail-safe reaping

Because GitHub is the source of truth ([ADR 0002](./0002-issue-agent-lifecycle.md)), local ephemeral worktrees are treated as disposable cattle rather than state to reconcile after crashes, reboots, or `SIGKILL`:

* **Per-agent namespacing:** Every runner namespaces its ephemeral worktrees under `<worktree_base>/<sanitized-agent-login>/` (for both explicit `--workdir` and default worktree roots, always outside the repository root and any trusted parent folders per [ADR 0003](./0003-stage-prompts-contracts-observability.md)) so multiple agents running on a shared host or clone never collide on worktree paths.
* **Untracked owner metadata:** Whenever `WorktreeManager` creates a worktree, it writes a JSON owner record (`agent`, `pid`, `run_id`, `worktree_path`, `branch`, `issue_number`, `created_at`) outside the tracked working tree under `<git-common-dir>/fabrica-worktrees/` alongside `<git-dir>/fabrica-holder` for peer diagnostics. Normal worktree disposal via RAII `WorktreeGuard` removes the worktree, local branch (when created by that guard), and owner metadata file.
* **Fail-safe PID liveness probing:** Because each `fabrica run` process mints a unique `run_id` per start and PID liveness is scoped to a single PID namespace per clone (mutable `/work` volumes must never be shared across containers), owner metadata (JSON or `<git-dir>/fabrica-holder` fallback) whose `agent` matches the current holder, `pid == current_holder.pid`, and `run_id != current_holder.run_id` is classified as `dead_pid` before consulting OS liveness—preventing container restarts that reuse PID 1 from treating their own crashed predecessors as live. Records from a different agent login with the same PID do not take this shortcut and retain fail-safe behavior. Otherwise, liveness checks avoid `unsafe` Rust—inspecting `/proc/<pid>/stat` (treating zombie `Z` and dead `X` states as dead) on Linux and `/bin/kill -0 <pid>` (`ESRCH` / `no such process` as dead, `EPERM` as alive) on other Unix platforms, and failing safe (treating the PID as alive) on any indeterminate error or non-Unix platform so a live worktree is never mistakenly reaped.
* **Reaping lifecycle and telemetry:** On startup, the runner reaps its own dead/orphaned Fabrica-owned worktrees (`dead_pid` or `missing_directory`) and executes `git worktree prune`. Before `create_feature_worktree` (Stage 3) and `reconstruct_remote_pr_worktree` (Stage 1 / Stage 5), the runner checks for branch conflicts and reaps any dead/orphaned Fabrica-owned worktree (whether owned by the same agent or a dead sibling agent on a shared clone), force-removing the worktree, pruning stale admin state, deleting the stale local branch and metadata, and emitting `worktree.reaped` telemetry.
* **Preservation invariants:** Live sibling-agent worktrees (live PID), unmanaged/human worktrees or branches (lacking Fabrica owner metadata), and the main repository root are never deleted; encountering any of them during setup returns a conflict error (`AlreadyExists`) without mutating the existing worktree or branch.

## Alternatives considered

### TypeScript on Node.js LTS for the outer runner

TypeScript on Node.js LTS was a strong candidate: Node.js LTS and `/etc/npmrc` (`packagefeedproxy.microsoft.io/npm/`) already exist in `.devcontainer/` and `.github/workflows/ci.yml`, fresh-worktree cold tests execute in a few seconds, and JSON/Markdown tooling is mature. We rejected TypeScript for the outer runner once we accounted for the planned Rust telemetry API service (Issues #19 and #22): splitting the runner in TypeScript and the telemetry service in Rust would force maintaining two full application toolchains in one monorepo and introduce cross-language schema drift across 25+ telemetry events and config contracts. Additionally, a single static Rust binary is cleaner for polyglot adopting repositories to run locally or embed via `COPY --from` without requiring Node.js on every developer host or custom project container.

### Go for the outer runner

Go also produces single static cross-platform binaries with fast compilation and strong subprocess/concurrency primitives. We rejected Go in favor of Rust because Rust provides stronger compile-time correctness guarantees for unattended security-sensitive orchestration (exhaustive algebraic state-machine enums, `SecretString` redaction newtypes, RAII `Drop` cleanup) and unifies the outer runner with the planned Rust telemetry API service in a single Cargo workspace rather than splitting the repository across Go and Rust.

### Python for the outer runner

Python offers wide familiarity and quick prototyping. We rejected Python because distributing a reliable CLI across polyglot hosts introduces interpreter and virtualenv friction, container layers grow larger, and runtime dynamic typing provides weaker guarantees for long-running state machines and structured schema contracts.

### Running Issue Agents inside GitHub Actions workflows

Executing Issue Agents as scheduled or event-driven GitHub Actions jobs would avoid operating external containers. We rejected GitHub Actions as the Issue Agent runtime because GitHub Copilot CLI authentication requires a user-owned account decoupled from repository actors, continuous polling consumes Actions runner minutes inefficiently, and orchestrating multi-identity peer review pools with isolated credentials and persistent caches is awkward in ephemeral workflow jobs. GitHub Actions remains the right surface for deterministic CI checks and release publishing.

### Container-only distribution without a standalone CLI binary

Distributing Fabrica solely as an OCI container image would reduce release matrix complexity. We rejected container-only distribution because contributors and adopting teams still need a lightweight host CLI for `fabrica init`, `fabrica doctor`, local prompt override debugging, and single-agent runs inside an existing devcontainer without Docker-in-Docker overhead.

### Sharing a single `CARGO_TARGET_DIR` across concurrent agent worktrees

Pointing every agent worktree at one shared `CARGO_TARGET_DIR` would avoid recompiling dependencies. We rejected a shared target directory because Cargo acquires a coarse build directory lock that serializes concurrent builds across sibling worktrees and risks artifact interference. Using `sccache` (`RUSTC_WRAPPER=sccache`) achieves cross-worktree compilation reuse safely without lock contention.

## Consequences

### Positive

* One unified Rust Cargo workspace serves both the outer Issue Agent runner and the planned Rust telemetry API service, guaranteeing compile-time schema consistency across `fabrica-core` telemetry events, configuration, and backlog models.
* Adopting repositories across any language ecosystem can consume Fabrica either as a zero-runtime static binary (`fabrica`) or as a multi-arch OCI container image (`ghcr.io/<owner>/fabrica-agent`), and can embed `/usr/local/bin/fabrica` cleanly into their own toolchain containers via `COPY --from`.
* Compile-time exhaustive enums, `SecretString` redaction wrappers, RAII ephemeral-directory cleanup, and `cargo clippy -- -D warnings` harden unattended runs and provide a strict local gate for self-hosted Issue Agents.
* Container-per-agent topology gives clear 1:1 `GH_TOKEN` identity isolation, simple Docker Compose onboarding for small teams, and direct portability to cloud container orchestrators.
* Startup health checks (`fabrica doctor`) catch missing binaries, incompatible `copilot` CLI flags, misconfigured tokens, or invalid read-only credentials before any work is claimed.

### Trade-offs and follow-up work

* Adding Rust to `.devcontainer/` increases container image build size and introduces a second runtime alongside Node.js LTS (which remains installed strictly for `markdownlint-cli2` in `./tools/check`).
* Cold Rust builds inside fresh Git worktrees are slower and use more disk space than interpreted stacks; `sccache`, a lean dependency tree, and prompt Stage 7 worktree removal mitigate this cost, and operators should size container worktree volumes accordingly.
* Corporate environments behind package proxies must configure an approved Cargo crates.io mirror (analogous to `/etc/npmrc`) rather than relying solely on the existing npm proxy.
* Publishing multi-platform binaries (`linux`/`macos`, `x86_64`/`aarch64`) and multi-arch OCI images adds a GitHub Actions release workflow to maintain once the runner reaches MVP (Issues #11–#13).

## Follow-up decisions

Subsequent issues and ADRs execute directly on this foundation:

* Provision ADR 0002 lifecycle labels, `.github/ISSUE_TEMPLATE/`, and `.fabrica/config.yml` incorporating optional `runner.min_version` (tracked in Issue #2)
* Scaffold the Rust Cargo workspace (`Cargo.toml`, `rust-toolchain.toml`, `crates/fabrica-core`, `crates/fabrica-runner`), update `.devcontainer/` with Rust + `sccache`, extend `./tools/check` and `.github/workflows/ci.yml`, and implement config loading, `fabrica doctor`, and `gh`/worktree wrappers (tracked in Issue #8)
* Implement the Backlog Issue parser, surgical row patcher, and `refs/fabrica/locks/backlog` lease client in `fabrica-core` and `fabrica-runner` (tracked in Issue #9)
* Implement the Copilot CLI stage harness, embedded prompt templates, output parsers, read-only GitHub App token minting, and NDJSON redacting logger (tracked in Issue #10)
* Implement Stages 1–7, `deploy/Dockerfile`, reference `deploy/compose.example.yml`, release packaging workflows, and two-agent bootstrap verification (tracked in Issues #11–#13)
* Design the Rust telemetry API service (`crates/fabrica-telemetry-api`), software factory database, central state ledger, outbox-first GitHub writes, and post-merge outcome verification reusing `crates/fabrica-core` (tracked in Issues #19 and #22)
