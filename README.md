---
title: Fabrica
description: GitHub-native software factory infrastructure enabling multiple GitHub Copilot CLI agents to take prioritized issues from backlog to merged on main
author: Tim Park
ms.date: 2026-12-09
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

Fabrica provides reusable infrastructure for operating a GitHub-native "software factory" that other projects can adopt. Multiple GitHub Copilot CLI agents work against a repository from client environments, coordinating through standard GitHub primitives to take prioritized issues from the backlog through implementation, review, CI verification, and merge onto `main`.

## Goals

* Maximize native GitHub and GitHub Copilot capabilities (Issues, Pull Requests, Reviews, Actions, and Copilot CLI) instead of introducing bespoke coordination servers.
* Track work in GitHub Issues with a central Backlog Issue for human-maintained priority order, updated directly by Issue Agents under an atomic Git-ref lock so concurrent agents never overwrite each other's changes.
* Interact with repositories through the `gh` CLI using per-role or per-agent `GH_TOKEN` identities decoupled from GitHub Copilot CLI authentication, enabling realistic human-like pull request authoring and independent reviews.
* Ship a reproducible development container capturing the baseline dependencies required by both human contributors and containerized agent clients.

## Repository layout

| Path                                                | Purpose                                                                                          |
|-----------------------------------------------------|--------------------------------------------------------------------------------------------------|
| [Cargo.toml](./Cargo.toml)                          | Unified Rust Cargo workspace (`fabrica-core`, `fabrica-git`, `fabrica-github`, `fabrica-runner`) |
| [crates/](./crates/)                                | Contract (`fabrica-core`), Implementation (`fabrica-git`, `fabrica-github`), Binary (`fabrica`)  |
| [docs/adrs/](./docs/adrs/README.md)                 | Architecture Decision Records and decision index                                                 |
| [tools/](./tools/README.md)                         | Repository provisioning, validation, and administration scripts                                  |
| [.github/workflows/](./.github/workflows/ci.yml)    | GitHub Actions CI workflow validating pull requests and pushes to `main`                         |
| [.devcontainer/](./.devcontainer/devcontainer.json) | Reproducible development container definition                                                    |
| [AGENTS.md](./AGENTS.md)                            | Repository map and working conventions for coding agents                                         |
| [README.md](./README.md)                            | Project overview, goals, and onboarding guide                                                    |

## Getting started

Open this repository in a Dev Container (VS Code Dev Containers, GitHub Codespaces, or the Dev Container CLI) to launch an environment pre-installed with `git`, `gh`, `copilot`, Node.js LTS, the pinned Rust toolchain (`rustfmt`, `clippy`), `sccache`, `jq`, `ripgrep`, and `shellcheck`.

The container configures npm globally via `/etc/npmrc` (`NPM_CONFIG_GLOBALCONFIG=/etc/npmrc`) to use the `https://packagefeedproxy.microsoft.io/npm/` registry proxy during feature installation and across every shell and Node.js version in the container, and sets `RUSTC_WRAPPER=sccache` (`SCCACHE_DIR=/var/cache/sccache`) for fast multi-worktree incremental Rust builds.

Verify the core tools and npm registry configuration after the container finishes building:

```bash
git --version
gh --version
copilot --version
rustc --version
cargo --version
sccache --version
npm config get registry
cargo run --bin fabrica -- doctor
```

### Configuring decoupled identities

Fabrica separates GitHub Copilot authentication from the GitHub repository actor identity:

1. Authenticate GitHub Copilot CLI with the user account that holds Copilot access.
2. Provide the repository actor identity to `gh` through `GH_TOKEN` (for a dedicated agent/role token or GitHub App installation token) or `gh auth login`.

```bash
export GH_TOKEN="<role-scoped-token>"
gh auth status
```

### Validating and submitting changes

Always implement changes on a feature branch, run `./tools/check` to validate your branch, commits, and Markdown formatting, and then create a Conventional Commit and pull request (or use `./tools/pr` to automate those steps):

```bash
git checkout -b feat/short-description
./tools/check
./tools/pr --all -m "feat: describe your change"
```

Pull requests targeting `main` and pushes to `main` automatically run `./tools/check` in GitHub Actions via [.github/workflows/ci.yml](./.github/workflows/ci.yml).

## Architecture decisions

Architectural choices and accepted trade-offs are recorded in [docs/adrs/README.md](./docs/adrs/README.md). Start with [ADR 0001: Monorepo Structure and Software Factory Foundations](./docs/adrs/0001-monorepo-structure.md) for repository foundations, [ADR 0002: Issue Agent Core Lifecycle](./docs/adrs/0002-issue-agent-lifecycle.md) for the seven-stage Issue Agent state machine, configuration model, and backlog locking protocol, [ADR 0003: Stage Prompt Templates, Runner-Copilot Output Contracts, and Observability](./docs/adrs/0003-stage-prompts-contracts-observability.md) for stage prompt overrides, `copilot` CLI invocation, structured output schemas, PR attempt markers, and logging, [ADR 0004: Backlog Issue Markdown Schema, Parser Tolerance, and Lock Protocol](./docs/adrs/0004-backlog-schema-parser-and-lock-protocol.md) for the Backlog Issue table contract, surgical row patching, prerequisite resolution, Git-ref lock edge cases, and human edit reconciliation, and [ADR 0005: Outer Runner Runtime, Packaging, and Downstream Repository Adoption](./docs/adrs/0005-outer-runner-runtime-packaging-and-adoption.md) for the Rust Cargo workspace runtime stack, static CLI and OCI container packaging, monorepo layout, devcontainer updates, and multi-agent pool topology.
