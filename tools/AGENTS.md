---
title: Tools Agent Guide
description: Operating and maintenance rules for Fabrica repository scripts
author: Tim Park
ms.date: 2026-12-16
ms.topic: reference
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
## Operating conventions

* Follow the root [execution mode](../AGENTS.md#execution-mode). Managed stages use only stage-permitted commands in the supplied worktree. Never run `./tools/pr`, push, or mutate GitHub in a managed stage.
* Work on a dedicated feature branch. In interactive work and managed writer stages, run `./tools/check` and fix failures before committing. Do not bypass branch checks for local development.
* **Interactive contributors only:** Use `./tools/pr` for validation, Conventional Commit, push and PR creation. Preview with `./tools/pr --dry-run`. Preview provisioning with `./tools/setup --dry-run` before applying it to a live repository.
* Guard every manual or scripted Backlog Issue update with [tools/backlog-lock](./README.md#toolsbacklog-lock) (`acquire`/`verify`/`release` or `exec`). Follow the [ownership and verification rules](../AGENTS.md#github-interactions-and-backlog-protocol) and [ADR 0004](../docs/adrs/0004-backlog-schema-parser-and-lock-protocol.md). For interactive edits to `timfpark/fabrica` or when `GH_TOKEN` lacks `Issues: write`, use `--gh-user timfpark` or `FABRICA_BACKLOG_GH_USER=timfpark` with the authorized `gh` keyring profile.

## Maintaining scripts

* Keep scripts self-contained, executable and deterministic. When adding, changing or removing scripts, update the [inventory and usage](./README.md#available-tools) in `tools/README.md`. Routine inventory changes do not require guide edits.
* `tools/check`, `tools/tests/**` and `**/AGENTS.md` require Stage 6 human sign-off (`needs-human`) under [merge.require_human_paths](../.fabrica/config.yml). Avoid incidental changes to these paths.
