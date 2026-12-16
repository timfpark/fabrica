---
title: Tools Agent Guide
description: Inventory and operating conventions for command-line scripts in the Fabrica tools directory
author: Tim Park
ms.date: 2026-12-10
ms.topic: reference
keywords:
  - agents
  - tools
  - inventory
  - validation
  - setup
  - pull request
estimated_reading_time: 2
---

## Tool inventory

| Tool                           | Purpose                                                                            | When to run                                                                       |
|--------------------------------|------------------------------------------------------------------------------------|-----------------------------------------------------------------------------------|
| [setup](./setup)               | Provisions the target GitHub repository (`origin` by default) for Fabrica usage    | When initializing ADR 0002 coordination labels and the central Backlog Issue      |
| [agent-pool](./agent-pool)     | Deprecated wrapper delegating to `fabrica pool` (or `./tools/cli pool`)            | Only for legacy scripts; prefer `fabrica pool` directly                           |
| [backlog-lock](./backlog-lock) | Acquires, verifies, inspects, and releases the `refs/fabrica/locks/backlog` lease  | Around every edit to the central Backlog Issue (supports `--gh-user <login>`)     |
| [cli](./cli)                   | Builds `fabrica` in Cargo release mode and executes it with forwarded arguments    | During local development (for example, `./tools/cli pool status` or `doctor`)     |
| [run-agent](./run-agent)       | Runs a local agent, pulling `main` and rebuilding between phases on `main` update  | During active local development prior to switching to versioned releases          |
| [start-api](./start-api)       | Builds the webapp and starts `fabrica-telemetry-api` using `pool.json` credentials | When running the local Observability Web UI and telemetry API alongside agents    |
| [start-webapp](./start-webapp) | Starts the Vite dev server for `webapp/` proxying `/v1` to `fabrica-telemetry-api` | When running or iterating on the Observability Web UI with HMR against local API  |
| [check](./check)               | Validates branch, commits, crate architecture, Markdown, ADRs, webapp, and Cargo   | Before committing changes or opening a pull request                               |
| [pr](./pr)                     | Runs `tools/check`, creates a Conventional Commit, pushes the branch, opens a PR   | Interactive publishing only                                                       |

See [tools/README.md](./README.md) for prerequisites, flags, and detailed usage examples for each script.

## Operating conventions

* Follow the root [execution mode](../AGENTS.md#execution-mode). Managed stages use the supplied worktree and run only stage-permitted tools. Never use `./tools/pr`, push, or mutate GitHub in a managed stage.
* Always implement changes on a dedicated feature branch; `./tools/check` rejects `main`, `master`, and detached `HEAD` unless `--allow-default-branch` is passed or `GITHUB_ACTIONS=true`.
* Run `./tools/check` before committing changes and resolve all reported failures.
* **Interactive contributors only:** Use `./tools/pr` once checks are clean to create a Conventional Commit, push the feature branch, and open a pull request via `gh` (preview with `./tools/pr --dry-run` when needed).
* Preview repository mutations with `./tools/setup --dry-run` before running `./tools/setup` against a live GitHub repository.
* Use `./tools/backlog-lock` (`acquire`/`verify`/`release` or `exec`) to guard manual or scripted Backlog Issue updates per [ADR 0004](../docs/adrs/0004-backlog-schema-parser-and-lock-protocol.md); pass `--gh-user timfpark` (or set `FABRICA_BACKLOG_GH_USER=timfpark`) when using the `timfpark` `gh` keyring profile.
* Keep scripts in `tools/` self-contained, executable, and deterministic so both humans and agents can invoke them consistently.
* When adding or changing a script in `tools/`, update both [tools/README.md](./README.md) and this inventory.
* **Reserved paths:** `tools/check` and `tools/tests/**` are listed in `merge.require_human_paths` ([.fabrica/config.yml](../.fabrica/config.yml)); PRs modifying the verification gate or its self-tests stop at the Stage 6 human merge gate (`needs-human`). Avoid incidental edits to these paths on unrelated PRs.
