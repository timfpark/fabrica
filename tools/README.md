---
title: Fabrica Tools
description: Command-line scripts for provisioning, validating, and operating Fabrica repositories
author: Tim Park
ms.date: 2026-12-09
ms.topic: reference
keywords:
  - tools
  - setup
  - check
  - cli
  - backlog
  - validation
estimated_reading_time: 3
---

## Overview

The `tools/` directory contains standalone shell scripts for provisioning, validating, and administering GitHub repositories managed by Fabrica. Repository interactions run through the `gh` CLI in accordance with [ADR 0001](../docs/adrs/0001-monorepo-structure.md) and [ADR 0002](../docs/adrs/0002-issue-agent-lifecycle.md).

## Available tools

| Tool             | Purpose                                                                         |
|------------------|---------------------------------------------------------------------------------|
| [setup](./setup) | Provisions the target GitHub repository (`origin` by default) for Fabrica usage |
| [check](./check) | Runs deterministic validation checks across the repository                      |

## `tools/setup`

`tools/setup` idempotently provisions a GitHub repository resolved from the `origin` Git remote:

1. Ensures the `fabrica:backlog` label exists in the repository.
2. Creates a pinned central `Backlog` issue with an empty prioritized work-item table matching the schema defined in [ADR 0001](../docs/adrs/0001-monorepo-structure.md) and [ADR 0002](../docs/adrs/0002-issue-agent-lifecycle.md).

If a single open `fabrica:backlog` issue already exists, the script leaves its contents untouched and pins it if needed. If multiple open `fabrica:backlog` issues exist, the script exits with an error instead of creating another duplicate.

### Prerequisites

* `git` (when resolving the repository from a Git remote)
* `gh` authenticated against the target GitHub host with repository issue and label permissions
* `jq`

### Usage

```bash
# Preview changes against the repository configured on 'origin'
./tools/setup --dry-run

# Provision the repository configured on 'origin'
./tools/setup

# Provision a different Git remote or explicit owner/repo
./tools/setup --remote upstream
./tools/setup --repo owner/name
```

## `tools/check`

`tools/check` runs deterministic validation checks across the repository before committing. Currently, it verifies Markdown compliance:

1. Checks YAML frontmatter delimiters, required fields, and `ms.date` ISO 8601 formatting across repository Markdown files.
2. Runs a pinned version of `markdownlint-cli2` against the repository's `.markdownlint.json` configuration.

### Check prerequisites

* `bash` and `git`
* Node.js (`npx`) or a matching local `markdownlint-cli2` binary

### Check usage

```bash
# Validate the entire repository
./tools/check

# Validate specific Markdown files or directories
./tools/check README.md docs/
```
