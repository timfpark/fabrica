---
title: Documentation Agent Guide
description: Directory map and operating conventions for architecture records and reference materials in docs
author: Tim Park
ms.date: 2026-12-12
ms.topic: reference
keywords:
  - agents
  - documentation
  - adrs
  - previous work
  - conventions
estimated_reading_time: 2
---

## Documentation map

| Path                                        | Contents                                                                                                  | When to read                                                                           |
|---------------------------------------------|-----------------------------------------------------------------------------------------------------------|----------------------------------------------------------------------------------------|
| [adrs/](./adrs/README.md)                   | Architecture Decision Records and index capturing accepted design choices and governed subsystems         | Before modifying governed subsystems or proposing new architectural changes            |
| [cli.md](./cli.md)                          | Canonical `fabrica` CLI reference covering subcommands, precedence, environment overrides, and exit codes | When invoking `fabrica` subcommands, configuring env overrides, or checking exit codes |
| [development.md](./development.md)          | Contributor setup, Dev Container environment, Cargo workspace crate map, and validation workflow          | When contributing to Fabrica itself or setting up a local development environment      |
| [operations.md](./operations.md)            | Multi-agent pool sizing, `fabrica init`, read-only App onboarding, container egress, and E2E runbook      | When deploying or operating an Issue Agent pool against a repository                   |
| [previous-work/](./previous-work/README.md) | Prior art and production case studies on autonomous coding agents and AI software factories               | When researching orchestration patterns, safety boundaries, review gates, or metrics   |

## Operating conventions

* Read the `Decision summary` of applicable ADRs in [docs/adrs/README.md](./adrs/README.md) before changing governed subsystems.
* Record consequential architectural choices in a new numbered ADR under `docs/adrs/` starting with a `Decision summary` section and declaring governed `subsystems` in YAML frontmatter (mirrored in the `Subsystems` column of [docs/adrs/README.md](./adrs/README.md)).
* Cross-link ADR amendments bidirectionally on `Status` lines: the new ADR's `Status` line must list `amends [ADR NNNN](./NNNN-slug.md)` (with a brief scope note), and every amended ADR's `Status` line must add `amended YYYY-MM-DD by [ADR NNNN](./NNNN-slug.md)` so readers starting from an older record can trace active amendments.
* Keep [docs/previous-work/README.md](./previous-work/README.md) up to date whenever reference documents are added, renamed, or removed in `docs/previous-work/`.
* Treat materials in `docs/previous-work/` as background context rather than binding repository rules; active design decisions live in `docs/adrs/`.
* Respect confidentiality notices on internal reference documents and do not publish restricted content externally.
* Include required YAML frontmatter (`title`, `description`) and validate documentation edits with `./tools/check` before committing.
