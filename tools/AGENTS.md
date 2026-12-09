---
title: Tools Agent Guide
description: Inventory and operating conventions for command-line scripts in the Fabrica tools directory
author: Tim Park
ms.date: 2026-12-09
ms.topic: reference
keywords:
  - agents
  - tools
  - inventory
  - validation
  - setup
estimated_reading_time: 2
---

## Tool inventory

| Tool               | Purpose                                                                           | When to run                                                            |
|--------------------|-----------------------------------------------------------------------------------|------------------------------------------------------------------------|
| [setup](./setup)   | Provisions the target GitHub repository (`origin` by default) for Fabrica usage   | When initializing a repository's `fabrica:backlog` label and issue     |
| [check](./check)   | Runs deterministic validation checks across the repository                        | Before committing changes                                              |

See [tools/README.md](./README.md) for prerequisites, flags, and detailed usage examples for each script.

## Operating conventions

* Run `./tools/check` before committing changes and resolve all reported failures before pushing or opening a pull request.
* Preview repository mutations with `./tools/setup --dry-run` before running `./tools/setup` against a live GitHub repository.
* Keep scripts in `tools/` self-contained, executable, and deterministic so both humans and agents can invoke them consistently.
* When adding or changing a script in `tools/`, update both [tools/README.md](./README.md) and this inventory.
