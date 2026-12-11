---
title: Fabrica
description: GitHub-native software factory infrastructure enabling multiple GitHub Copilot CLI agents to take prioritized issues from backlog to merged on main
author: Tim Park
ms.date: 2026-12-10
ms.topic: overview
keywords:
  - software factory
  - github copilot cli
  - github issues
  - automation
  - devcontainer
estimated_reading_time: 3
---

## Overview

Fabrica is a GitHub-native "software factory" runner that enables one or more GitHub Copilot CLI Issue Agents to take prioritized GitHub Issues from a central Backlog Issue through readiness assessment, implementation in isolated Git worktrees, deterministic local verification, and pull request creation — coordinating solely through standard GitHub primitives (`Issues`, `Pull Requests`, `Reviews`, `Actions`, and an atomic Git-ref lock).

## Goals

* Maximize native GitHub and GitHub Copilot capabilities instead of introducing bespoke coordination servers.
* Track prioritized work in a pinned central GitHub Backlog Issue, updated directly by Issue Agents under an atomic short-TTL Git-ref lock (`refs/fabrica/locks/backlog`) so concurrent agents never overwrite each other's changes.
* Decouple GitHub Copilot CLI authentication from per-agent repository actor tokens (`GH_TOKEN`), keeping write tokens unreachable from Copilot subprocesses while supporting optional short-lived read-only GitHub App credentials for live `gh` reads inside stages.
* Run the exact same deterministic local validation gate (`checks.local_command`) before pushing that human contributors run locally.
* Maximize observability and metrics over this whole process for comprehensive understanding about what is happening.

## Installing Fabrica

Prebuilt release binaries and multi-arch `ghcr.io` container images ([ADR 0005](./docs/adrs/0005-outer-runner-runtime-packaging-and-adoption.md)) are planned; today, install `fabrica` from a local clone of this repository:

### Prerequisites

* `git >= 2.38`
* `gh >= 2.50` (GitHub CLI)
* `copilot >= 1.0.0` (GitHub Copilot CLI)
* Stable Rust toolchain (see [rust-toolchain.toml](./rust-toolchain.toml)) to build `fabrica` from source

### Build and install the CLI

```bash
git clone https://github.com/timfpark/fabrica.git
cd fabrica
cargo install --path crates/fabrica-runner --locked
fabrica version
```

*(If you are running directly out of a `fabrica` checkout without installing globally, you can substitute `./tools/cli` for `fabrica` in the commands below.)*

## Adopting Fabrica in a repository

Downstream repositories do not vendor Fabrica source code. Opt a repository into Fabrica in three steps:

### 1. Provision GitHub labels and the central Backlog Issue

Run `tools/setup` from your `fabrica` checkout against the target repository (preview first with `--dry-run`):

```bash
./tools/setup --repo <owner>/<repo> --dry-run
./tools/setup --repo <owner>/<repo>
```

This idempotently creates the ADR 0002 coordination labels (`fabrica:backlog`, `needs-review`, `needs-clarification`, `needs-human`, `needs-triage`, `require-human-merge`, `blocked`) and creates and pins the central Backlog Issue (`fabrica:backlog`) with the canonical six-column Markdown table (`#`, `Work item`, `Subsystems`, `Owner`, `Outcome`, `Prerequisite`).

### 2. Commit repository configuration on `main`

Add these lightweight declarative files to the target repository's `main` branch (Fabrica reads `.fabrica/config.yml` and `.fabrica/prompts/` exclusively from `origin/main` so feature branches cannot tamper with agent settings):

* **`.fabrica/config.yml`** (`version: 1`) — copy [.fabrica/config.yml](./.fabrica/config.yml) as a starter and set `checks.local_command` to your repository's canonical local verification command (or `null` to disable), plus your preferred stage models and limits.
* **`.github/ISSUE_TEMPLATE/`** — issue forms that default newly filed human issues to the `needs-triage` label (see [.github/ISSUE_TEMPLATE/](./.github/ISSUE_TEMPLATE/)).
* **`AGENTS.md`** (and optional `.fabrica/prompts/<stage>.append.md`) — repository coding standards and instructions loaded by Copilot CLI stages.

To queue work for agents, triage an issue (remove `needs-triage`) and add a row to the central Backlog Issue table with an empty `Owner` cell and `None` (or `#<prereq>`) in `Prerequisite`.

### 3. Configure decoupled identities

Fabrica strictly separates GitHub Copilot CLI authentication from the repository actor identity (`GH_TOKEN`):

1. **Authenticate GitHub Copilot CLI** with the account that holds Copilot access (`copilot /login` or `COPILOT_GITHUB_TOKEN`). When running with `copilot.sandbox: true` (the default in [.fabrica/config.yml](./.fabrica/config.yml)), configure `COPILOT_HOME/settings.json` (or `~/.copilot/settings.json`) to disable sandbox token forwarding per [ADR 0003](./docs/adrs/0003-stage-prompts-contracts-observability.md):

   ```json
   {
     "sandbox": {
       "auth": {
         "gh": false,
         "git": false
       }
     }
   }
   ```

2. **Provide a per-agent `GH_TOKEN`** distinct from your Copilot token, with repository permissions to read/write Issues, Pull Requests, and Contents (used by the outer runner for polling, `refs/fabrica/locks/backlog`, branch pushes, and PR creation — never exposed to `copilot` subprocesses):

   ```bash
   export GH_TOKEN="<agent-role-token>"
   ```

   Ensure the target repository's local clone uses an HTTPS `origin` remote (`https://github.com/<owner>/<repo>.git`) so the runner can push feature branches cleanly via `GH_TOKEN`.

3. *(Optional)* **Enable live read-only `gh` access inside Copilot stages** by supplying a separate read-only GitHub App (`FABRICA_GITHUB_READ_APP_ID` and `FABRICA_GITHUB_READ_APP_KEY_FILE`) or fine-grained PAT (`FABRICA_GITHUB_READ_TOKEN`, `github_pat_`) scoped strictly to read permissions. Classic (`ghp_`) and OAuth (`gho_`) tokens are rejected by `fabrica doctor`.

## Running an Issue Agent

From a local clone of the target repository, run preflight diagnostics first without mutating GitHub:

```bash
fabrica doctor --log-format pretty
```

`fabrica doctor` validates tool versions (`git`, `gh`, `copilot`), required non-interactive Copilot CLI flags, decoupled auth and `settings.json`, optional read-only GitHub credentials, `.fabrica/config.yml` precedence (loaded from `origin/main`), target repository resolution, and central Backlog Issue discovery. You can also dry-run prompt rendering with `fabrica render-prompt --stage readiness --issue <n>`.

Once `fabrica doctor` passes, run a single poll/execution cycle or start the continuous polling loop:

```bash
# Execute a single Stage 1-3 cycle and exit
fabrica run --once --log-format pretty

# Run continuously (polls on polling.interval_seconds; stops cleanly on SIGTERM/SIGINT)
fabrica run --log-format pretty
```

Common runtime overrides (CLI flags > environment variables > `.fabrica/config.yml` > defaults):

* `--repo <owner>/<repo>` / `FABRICA_REPO`: override the target repository.
* `--workdir <path>`: base directory for isolated Git worktrees (must sit outside the repository root and any trusted parent folder; defaults to `<temp_dir>/fabrica-worktrees`).
* `--model <model>` / `FABRICA_MODEL` / `FABRICA_MODEL_<STAGE>`: override Copilot models globally or per stage.
* `--max-credits-per-issue <n>` / `FABRICA_MAX_CREDITS_PER_ISSUE`: cap cumulative AI credits spent across all stages for one issue.
* `--log-format json|pretty`: emit ingestion-ready NDJSON (default) or human-readable logs to `stderr`.

### Current lifecycle coverage

The Bootstrap Agent MVP runs **Stage 1** (Tier 1 resume of assigned issues and Tier 3 CONWIP/prerequisite backlog claiming with two-step sole-ownership verification), **Stage 2** (readiness assessment across `ready`, `needs_clarification`, `already_resolved`, and `too_complex`), and **Stage 3** (isolated `issue/<n>-<slug>` worktree implementation, deterministic pre-push `checks.local_command` verification with bounded `ci_fix` retries, branch push, PR creation with `Closes #<n>`, runner-verified `## Validation`, and `needs-review`, plus locked Backlog updates). Peer code review / PR convergence (Stages 4–5, `#12`) and automated merge / follow-up cleanup (Stages 6–7, `#13`) are handled manually until those stories land.

## Contributing and development

For contributing to Fabrica itself — including the Dev Container setup, full seven-crate Cargo workspace layout, `./tools/check`, and `./tools/pr` — see the [Development Guide](./docs/development.md) and [AGENTS.md](./AGENTS.md).

## Architecture decisions

Architectural choices and accepted trade-offs are recorded in [docs/adrs/README.md](./docs/adrs/README.md):

* [ADR 0001: Monorepo Structure and Software Factory Foundations](./docs/adrs/0001-monorepo-structure.md)
* [ADR 0002: Issue Agent Core Lifecycle](./docs/adrs/0002-issue-agent-lifecycle.md)
* [ADR 0003: Stage Prompt Templates, Runner-Copilot Output Contracts, and Observability](./docs/adrs/0003-stage-prompts-contracts-observability.md)
* [ADR 0004: Backlog Issue Markdown Schema, Parser Tolerance, and Lock Protocol](./docs/adrs/0004-backlog-schema-parser-and-lock-protocol.md)
* [ADR 0005: Outer Runner Runtime, Packaging, and Downstream Repository Adoption](./docs/adrs/0005-outer-runner-runtime-packaging-and-adoption.md)
