---
title: Tools Agent Guide
description: Operating and maintenance rules for Fabrica repository scripts
author: Tim Park
ms.date: 2026-12-16
ms.topic: reference
---

## Operating conventions

* Follow the root [execution mode](../AGENTS.md#execution-mode). Managed stages use only stage-permitted commands in the supplied worktree. Never run `./tools/pr`, push, or mutate GitHub in a managed stage.
* Work on a dedicated feature branch. In interactive work and managed writer stages, run `./tools/check` and fix failures before committing. Do not bypass branch checks for local development.
* **Interactive contributors only:** Use `./tools/pr` for validation, Conventional Commit, push and PR creation. Preview with `./tools/pr --dry-run`. For [repository setup and upgrades](./README.md#repository-provisioning), run `fabrica onboard` and review the plan before confirming writes. Use `fabrica init --dry-run` for a noninteractive preview or `./tools/cli init --dry-run` from source.
* Guard every manual or scripted Backlog Issue update with [`fabrica backlog lock`](../docs/cli.md#fabrica-backlog-lock) (`./tools/cli backlog lock` from source). Use `acquire`/`verify`/`release` or `exec` and follow the [ownership and verification rules](../AGENTS.md#github-interactions-and-backlog-protocol) and [ADR 0004](../docs/adrs/0004-backlog-schema-parser-and-lock-protocol.md). For interactive edits to `timfpark/fabrica` or when `GH_TOKEN` lacks `Issues: write`, use `--gh-user timfpark` or `FABRICA_BACKLOG_GH_USER=timfpark` with the authorized `gh` keyring profile.

## Maintaining scripts

* Keep scripts self-contained, executable and deterministic. When adding, changing or removing scripts, update the [inventory and usage](./README.md#available-tools) in `tools/README.md`. Routine inventory changes do not require guide edits.
* `tools/check`, `tools/tests/**` and `**/AGENTS.md` require Stage 6 human sign-off (`needs-human`) under [merge.require_human_paths](../.fabrica/config.yml). Avoid incidental changes to these paths.
