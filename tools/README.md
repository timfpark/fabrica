---
title: Fabrica Tools
description: Command-line scripts for provisioning, validating, and operating Fabrica repositories
author: Tim Park
ms.date: 2026-12-10
ms.topic: reference
keywords:
  - tools
  - setup
  - check
  - pr
  - cli
  - backlog
  - validation
estimated_reading_time: 4
---

## Overview

The `tools/` directory contains standalone shell scripts for provisioning, validating, and administering GitHub repositories managed by Fabrica. Repository interactions run through the `gh` CLI in accordance with [ADR 0001](../docs/adrs/0001-monorepo-structure.md) and [ADR 0002](../docs/adrs/0002-issue-agent-lifecycle.md).

## Available tools

| Tool             | Purpose                                                                          |
|------------------|----------------------------------------------------------------------------------|
| [setup](./setup) | Provisions the target GitHub repository (`origin` by default) for Fabrica usage  |
| [check](./check) | Runs deterministic validation checks across the repository                       |
| [pr](./pr)       | Runs checks, creates a Conventional Commit, pushes the branch, and opens a PR    |

## `tools/setup`

`tools/setup` idempotently provisions a GitHub repository resolved from the `origin` Git remote (staying aligned with the future `fabrica init` contract in [ADR 0005](../docs/adrs/0005-outer-runner-runtime-packaging-and-adoption.md)):

1. Ensures all seven [ADR 0002](../docs/adrs/0002-issue-agent-lifecycle.md) coordination labels exist in the repository without overwriting existing labels.
2. Creates a pinned central `Backlog` issue with an empty prioritized work-item table matching the schema defined in [ADR 0001](../docs/adrs/0001-monorepo-structure.md), [ADR 0002](../docs/adrs/0002-issue-agent-lifecycle.md), and [ADR 0004](../docs/adrs/0004-backlog-schema-parser-and-lock-protocol.md).

If a single open `fabrica:backlog` issue already exists, the script leaves its contents untouched and pins it if needed. If multiple open `fabrica:backlog` issues exist, the script exits with an error instead of creating another duplicate. Repository-tracked configuration lives in [.fabrica/config.yml](../.fabrica/config.yml) and human-filed issue templates live in [.github/ISSUE_TEMPLATE/](../.github/ISSUE_TEMPLATE/).

### Coordination labels

| Label                 | Color     | Description                                                          |
|-----------------------|-----------|----------------------------------------------------------------------|
| `fabrica:backlog`     | `#1d76db` | Identifies the open central Backlog Issue                            |
| `needs-review`        | `#fbca04` | Pull request awaits Stage 4 peer review                              |
| `needs-clarification` | `#d93f0b` | Specification needs human answers or decomposition before claiming   |
| `needs-human`         | `#b60205` | Requires human intervention, close confirmation, or manual merge     |
| `needs-triage`        | `#5319e7` | New or follow-up issue awaiting human triage before entering backlog |
| `require-human-merge` | `#e99695` | Forces Stage 6 to stop at the human merge gate before merging        |
| `blocked`             | `#6e7781` | Issue is blocked and excluded from autonomous agent claiming         |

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

`tools/check` runs deterministic validation checks across the repository before committing or opening a pull request:

1. Verifies the repository is on a non-default feature branch rather than `main`, `master`, or a detached `HEAD` (skipped when `--allow-default-branch` is passed or `GITHUB_ACTIONS=true`).
2. Validates that non-merge commits on the current branch ahead of the base branch use Conventional Commits subject formatting (`<type>[(<scope>)][!]: <description>`, at most 100 characters).
3. Checks YAML frontmatter delimiters, required fields, and `ms.date` ISO 8601 formatting across repository Markdown files.
4. Runs a pinned version of `markdownlint-cli2` against the repository's `.markdownlint.json` configuration.

### Check prerequisites

* `bash` and `git`
* Node.js (`npx`) or a matching local `markdownlint-cli2` binary

### Check usage

```bash
# Validate the entire repository on your feature branch
./tools/check

# Validate specific Markdown files or directories
./tools/check README.md docs/

# Allow running checks on the default branch (for example, after pulling main)
./tools/check --allow-default-branch
```

## `tools/pr`

`tools/pr` encodes the standard branch-to-PR workflow in a single deterministic command:

1. Confirms the repository is on a non-default feature branch.
2. Runs `./tools/check` and aborts if any validation fails.
3. When uncommitted changes exist, validates the provided Conventional Commit message, stages changes (when `--all` is passed; otherwise commits staged changes and rejects unstaged or untracked files), and creates the commit.
4. Pushes the feature branch to the remote with upstream tracking (`git push -u`).
5. Opens a pull request targeting the base branch via `gh pr create` (or reports the existing open pull request URL if one is already open for the branch).

### PR prerequisites

* `bash` and `git`
* `gh` authenticated against the target GitHub host with pull request write permissions
* All `./tools/check` prerequisites

### PR usage

```bash
# Preview checks, commit, push, and PR creation without modifying Git or GitHub
./tools/pr --dry-run --all -m "feat(tools): add pull request helper"

# Stage all changes, run checks, commit, push, and open a pull request
./tools/pr --all -m "feat(tools): add pull request helper"

# Commit already-staged changes with a custom PR title, body, draft flag, and label
./tools/pr -m "fix(tools): handle empty branch list" \
  --title "Handle empty branch list in tools/check" \
  --body "Closes #42" \
  --label needs-review \
  --draft

# Push existing branch commits and open a pull request (when working tree is clean)
./tools/pr
```
