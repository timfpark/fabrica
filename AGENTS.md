---
title: Agent Guide
description: Repository map and operating conventions for GitHub Copilot CLI and coding agents working in Fabrica
author: Tim Park
ms.date: 2026-12-12
ms.topic: reference
keywords:
  - agents
  - repository map
  - conventions
  - github cli
estimated_reading_time: 2
---

## Execution mode

**Interactive contributors** follow the [development workflow](#development-workflow) below, including publishing the branch and opening a pull request.

**Fabrica-managed stages** follow the active stage prompt and output contract over any conflicting guide. Never run `./tools/pr`, push, or mutate GitHub. The outer runner publishes commits, opens or updates PRs, and handles all GitHub writes. Use `gh` only for permitted reads.

* **Stages 3 and 5:** Run `./tools/check` in the supplied worktree before committing and leave it clean. Make local Conventional Commits for implementation, feedback fixes, and CI fixes; complete the merge commit for conflict resolution. Do not create commits for feedback without file changes or a verified transient CI flake.
* **Stages 2, 4, and 7:** Stay read-only. Do not edit files or commit. Return a readiness verdict (Stage 2), a static review without running local build or test scripts (Stage 4), or follow-up proposals without filing issues (Stage 7).

## Repository map

| Path                                                                                     | Contents                                                                                                                                                    |
|------------------------------------------------------------------------------------------|-------------------------------------------------------------------------------------------------------------------------------------------------------------|
| [Cargo.toml](./Cargo.toml)                                                               | Unified Rust Cargo workspace manifest (workspace members, shared lints, and dependencies)                                                                   |
| [crates/](./crates/AGENTS.md)                                                            | Rust workspace crates (`Contract`, `Implementation`, `Binary`); see each crate's `crates/<crate>/README.md` as the single source of truth                   |
| [webapp/](./webapp/AGENTS.md)                                                            | Observability Web UI workspace (React 19, TypeScript 6, Vite 8 SPA, CSS Modules, Oxlint/Prettier/Vitest quality gates per ADR 0008 and ADR 0009)            |
| [.github/instructions/rust.instructions.md](./.github/instructions/rust.instructions.md) | Four-kind Rust crate dependency architecture (`Kit`, `Contract`, `Implementation`, `Binary`), workspace lints, and validation rules                         |
| [deploy/](./deploy/)                                                                     | Container packaging and onboarding assets (`Dockerfile`, `compose.example.yml`, reference read-only `github-app-manifest.readonly.json`)                    |
| [.fabrica/config.yml](./.fabrica/config.yml)                                             | Shared Issue Agent configuration (`version: 1`: models, checks, review/merge gates, limits, locks, OTel)                                                    |
| [docs/](./docs/AGENTS.md)                                                                | Documentation map and operating conventions (`docs/adrs/`, `docs/cli.md`, `docs/development.md`, `docs/operations.md`, `docs/previous-work/`)               |
| [docs/adrs/](./docs/adrs/README.md)                                                      | Architecture Decision Records and index; read `Decision summary` sections before editing                                                                    |
| [tools/](./tools/AGENTS.md)                                                              | Inventory and operating conventions for repository scripts (`tools/setup`, `tools/backlog-lock`, `tools/cli`, `tools/run-agent`, `tools/check`, `tools/pr`) |
| [.github/ISSUE_TEMPLATE/](./.github/ISSUE_TEMPLATE/)                                     | GitHub issue forms defaulting human-filed issues to `needs-triage` per ADR 0002                                                                             |
| [.github/workflows/](./.github/workflows/ci.yml)                                         | GitHub Actions CI (`ci.yml`: `./tools/check --skip-rust`, Rust fmt/clippy/test) and release packaging (`release.yml`: static binaries + OCI images)         |
| [.devcontainer/](./.devcontainer/devcontainer.json)                                      | Dev container image and official CLI features (`git`, `gh`, `copilot`, Node.js LTS, Rust + `sccache`)                                                       |
| [README.md](./README.md)                                                                 | Project goals, quickstart, and identity setup                                                                                                               |
| [AGENTS.md](./AGENTS.md)                                                                 | Repository map and working rules for agents                                                                                                                 |

## Operating conventions

### Development workflow

For interactive changes:

1. Always implement changes on a dedicated feature branch (never directly on `main`), using a descriptive name such as `feat/<short-description>`, `fix/<short-description>`, or `issue/<n>-<slug>`.
2. Run `./tools/check` to confirm branch, Conventional Commit, Markdown, and Rust workspace checks pass before committing or opening a pull request.
3. Once checks are clean, create a Conventional Commit (for example, `feat(tools): add pull request helper`), push the branch, and open a pull request targeting `main`.
4. Use `./tools/pr` to automate steps 2 and 3 (run `./tools/check`, create a Conventional Commit, push the branch, and open a pull request via `gh`), or preview the steps with `./tools/pr --dry-run`.

* Every Markdown file in the repository must include valid YAML frontmatter (`title` and `description`, or `description` and `applyTo` for `.github/**/*.instructions.md`) and conform to `.markdownlint.json`; `./tools/check` enforces both.
* Pull requests targeting `main` and pushes to `main` automatically run `./tools/check` through [.github/workflows/ci.yml](./.github/workflows/ci.yml). Inspect failed CI job logs with `gh run view --log-failed`.
* See [tools/AGENTS.md](./tools/AGENTS.md) for the full script inventory and usage conventions.

### Reserved paths and human merge gates

[.fabrica/config.yml](./.fabrica/config.yml) defines `merge.require_human_paths` (`.fabrica/**`, `.github/workflows/**`, `.github/instructions/**`, `**/AGENTS.md`, `tools/check`, `tools/tests/**`, `crates/fabrica-core/prompts/**`, and `deploy/**`). Any pull request touching these paths stops at the Stage 6 human merge gate (`needs-human`).

* Avoid incidental edits to reserved paths in unrelated feature or bug-fix PRs so autonomous merges are not blocked unnecessarily.
* Document routine crate module and capability changes in `crates/<crate>/README.md` rather than duplicating them in `AGENTS.md`.

### Architecture decisions

Read the `Decision summary` of applicable records in [docs/adrs/](./docs/adrs/README.md) before changing governed subsystems. Record consequential architectural choices in a new numbered ADR under `docs/adrs/` and add it to the index table in [docs/adrs/README.md](./docs/adrs/README.md).

### GitHub interactions

Use the `gh` CLI for repository interactions permitted by your [execution mode](#execution-mode), including creating or commenting on issues, opening and reviewing pull requests, and inspecting GitHub Actions runs and logs.

* Automated agent pools use per-agent GitHub App identities (`FABRICA_AGENT_APP_ID` + `FABRICA_AGENT_APP_KEY_FILE`, provisioned via `fabrica pool`) alongside `GH_TOKEN` machine-user accounts and interactive `gh` keyring profiles per [ADR 0006](./docs/adrs/0006-github-app-agent-identities.md).
* Keep repository authentication decoupled from GitHub Copilot CLI credentials.
* Do not assume an agent can approve its own pull request; follow per-role identity boundaries for authoring and reviewing changes.
* Never commit tokens, credentials, or environment-specific secrets.

### Backlog protocol

Interactive contributors and the outer runner handle claims and backlog updates.

Fabrica tracks work in GitHub Issues using a central Backlog Issue paired with individual work-item issues (see [ADR 0001](./docs/adrs/0001-monorepo-structure.md), [ADR 0002](./docs/adrs/0002-issue-agent-lifecycle.md), and [ADR 0006](./docs/adrs/0006-github-app-agent-identities.md)):

* Read the central Backlog Issue (discovered via `.fabrica/config.yml` or the `fabrica:backlog` label) via `gh issue view` to inspect priority order, owners, and prerequisites.
* Follow actor-appropriate claiming per [ADR 0006](./docs/adrs/0006-github-app-agent-identities.md): GitHub App `[bot]` agents cannot be assigned to issues, so they claim issues directly under the atomic `refs/fabrica/locks/backlog` lease (`Owner: @<slug>[bot]`) and claim peer PR reviews via canonical `<!-- fabrica:review-claim ... -->` comments; human contributors and `GH_TOKEN` user accounts claim issues via native GitHub `assignees` (also preserved for human escalations) and verify sole ownership before editing the Backlog Issue.
* Guard every edit to the central Backlog Issue with the atomic `refs/fabrica/locks/backlog` lease, surgical row patching, and post-write verification per [ADR 0002](./docs/adrs/0002-issue-agent-lifecycle.md) and [ADR 0004](./docs/adrs/0004-backlog-schema-parser-and-lock-protocol.md).
* Use `./tools/backlog-lock` (`acquire`, `verify`, `release`, `status`, or `exec`) for deterministic locking and unlocking around Backlog Issue updates. When editing `timfpark/fabrica`'s Backlog Issue interactively (or when `GH_TOKEN` lacks `Issues: write`), pass `--gh-user timfpark` (or set `FABRICA_BACKLOG_GH_USER=timfpark`) so `tools/backlog-lock` authenticates through the `timfpark` `gh` keyring profile.
* Interactive contributors and the outer runner file follow-up stories as individual issues labeled `needs-triage` and assigned to a human rather than inserting un-triaged items directly into the prioritized Backlog Issue table.
