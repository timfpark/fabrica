---
title: Agent Guide
description: Repository map and operating conventions for GitHub Copilot CLI and coding agents working in Fabrica
author: Tim Park
ms.date: 2026-12-09
ms.topic: reference
keywords:
  - agents
  - repository map
  - conventions
  - github cli
estimated_reading_time: 2
---

## Repository map

| Path                                                | Contents                                                                                  |
|-----------------------------------------------------|-------------------------------------------------------------------------------------------|
| [docs/adrs/](./docs/adrs/README.md)                 | Architecture Decision Records and index; read `Decision summary` sections before editing  |
| [tools/](./tools/AGENTS.md)                         | Inventory and operating conventions for repository scripts (`tools/setup`, `tools/check`) |
| [.devcontainer/](./.devcontainer/devcontainer.json) | Dev container image and official CLI features (`git`, `gh`, `copilot`, Node.js LTS)       |
| [README.md](./README.md)                            | Project goals, quickstart, and identity setup                                             |
| [AGENTS.md](./AGENTS.md)                            | Repository map and working rules for agents                                               |

## Operating conventions

### Validation

Run `./tools/check` before committing changes to validate the repository. See [tools/AGENTS.md](./tools/AGENTS.md) for the inventory of available scripts.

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
* Guard every edit to the central Backlog Issue with the atomic `refs/fabrica/locks/backlog` lease, surgical row patching, and post-write verification per [ADR 0002](./docs/adrs/0002-issue-agent-lifecycle.md).
* File newly discovered follow-up stories as individual issues labeled `needs-triage` and assigned to a human rather than inserting un-triaged items directly into the prioritized Backlog Issue table.
