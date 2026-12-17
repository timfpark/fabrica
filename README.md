---
title: Fabrica
description: GitHub-native software factory infrastructure enabling multiple GitHub Copilot CLI agents to take prioritized issues from backlog to merged on main
author: Tim Park
ms.date: 2026-12-12
ms.topic: overview
keywords:
  - software factory
  - github copilot cli
  - github issues
  - automation
  - observability
estimated_reading_time: 3
---

> [!CAUTION]
> ☢️ **This is dangerous prototype code. Do not use.** ☢️

## Overview

Fabrica is a GitHub-native software factory runner and observability stack built as a 10-crate Rust workspace ([Cargo.toml](./Cargo.toml)). Multiple GitHub Copilot CLI Issue Agents take prioritized GitHub Issues from a pinned central Backlog Issue through readiness, isolated worktree implementation, deterministic local validation, cross-model peer review, PR convergence, automated merging with reserved-path human gates, backlog unblocking, and follow-up discovery—coordinating solely through GitHub primitives (`Issues`, `Pull Requests`, `Reviews`, `Actions`, and an atomic Git-ref lock).

Alongside the Issue Agent runner, Fabrica ships a phased telemetry and observability stack (`fabrica-telemetry`, SQLite and PostgreSQL storage adapters, and batched runner HTTP event shipping and live heartbeats) designed to power a read-only multi-repo fleet and KPI dashboard ([ADR 0007](./docs/adrs/0007-telemetry-database-state-ledger-and-outbox.md)–[ADR 0009](./docs/adrs/0009-webapp-implementation-architecture.md)).

## Goals

* Maximize native GitHub and GitHub Copilot capabilities rather than introducing bespoke coordination servers.
* Track prioritized work in a pinned central GitHub Backlog Issue guarded by an atomic short-TTL Git-ref lock (`refs/fabrica/locks/backlog`).
* Decouple Copilot CLI authentication (`COPILOT_HOME` or `COPILOT_GITHUB_TOKEN`) from per-agent repository identities (GitHub Apps via `fabrica pool` or `GH_TOKEN`), keeping write tokens unreachable from Copilot subprocesses while supporting read-only GitHub App context.
* Run the same deterministic local validation gate (`checks.local_command`) before pushing that human contributors run locally.
* Emit structured, redacted telemetry, metrics, and live heartbeats across the entire lifecycle.

## Quickstart

**Prerequisites:** `git >= 2.38`, `gh >= 2.50`, `copilot >= 1.0.0`, and the pinned Rust toolchain ([rust-toolchain.toml](./rust-toolchain.toml)) when building from source. Tagged releases (`vX.Y.Z`) also publish static `fabrica` binaries on GitHub Releases and multi-arch `ghcr.io/<owner>/fabrica-agent` OCI images.

### 1. Install `fabrica`

```bash
git clone https://github.com/timfpark/fabrica.git
cd fabrica
cargo install --path crates/fabrica-runner --locked
fabrica version
```

*(Running directly from a source checkout without installing globally? Substitute `./tools/cli` for `fabrica`, or use `./tools/run-agent` for auto-rebuilding local development runs.)*

### 2. Initialize a target repository

From the target checkout, run [`fabrica onboard`](./docs/cli.md#fabrica-onboard). Confirm the target, review the proposed files and GitHub changes, then confirm separately to provision labels, pin the Backlog Issue and open a setup PR. Review and merge the PR yourself, then rerun `fabrica onboard` to verify ownership and default-branch protection. A human administrator can review and confirm creation of a missing Ruleset. For noninteractive setup instead:

```bash
fabrica init --repo <owner>/<repo> --dry-run
fabrica init --repo <owner>/<repo>
```

If using `init`, commit the generated `.fabrica/config.yml`, `.github/ISSUE_TEMPLATE/`, and your `AGENTS.md` on the default branch and [activate default-branch protection](./docs/operations.md#activate-default-branch-protection-before-upgrading-runners).

### 3. Provision agent identities and configure Copilot auth

[Set up isolated Copilot sign-in](./docs/operations.md#decoupled-copilot-cli-authentication) before the final `fabrica onboard` pass. Choose a shared or repository pool. Start with `Alejandro,Beatriz,Carlos` or reuse just the names you need, such as `Alejandro,Carlos,Fernanda`. Confirm missing registrations and installations separately, including the shared read-only App. After any interruption, finish pending browser steps and rerun with the same pool and names.

Alternatively, provision a pool directly and load one agent's credentials:

```bash
fabrica pool provision --count 4 --dry-run
fabrica pool provision --count 4
fabrica pool status
eval "$(fabrica pool env --name alejandro)"
```

See the [Operations and Multi-Agent Pool Runbook](./docs/operations.md) for one-time `COPILOT_HOME/settings.json` bootstrap, `COPILOT_GITHUB_TOKEN`, manual PAT fallback, multi-agent Compose deployment, and container egress sandboxing, and the [Fabrica CLI Reference](./docs/cli.md) for all `fabrica pool` flags and environment overrides.

### 4. Verify and run

`fabrica onboard` rechecks protection and runs online doctor for every selection. If one fails, correct the reported problem and rerun. Only **Launch ready** includes the pinned Backlog link and one command block per agent. Run each in a separate terminal for a fresh clone with just the selected peers. Onboarding never starts agents or queues work. To queue your first triaged issue, [add it to the Backlog](./docs/operations.md#launch-and-queue-the-first-issue).

For manual setup, run these commands in each agent's own checkout with its environment loaded:

```bash
# Run non-mutating startup preflight checks
fabrica doctor --log-format pretty

# Run one Stage 1-7 poll/execution cycle, or start the continuous polling loop
fabrica run --once --log-format pretty
fabrica run --log-format pretty

# Local development alternative that auto-rebuilds between phases when origin/main advances
./tools/run-agent --agent alejandro --log-format pretty
```

## Lifecycle coverage (Stages 1–7)

Fabrica implements the full seven-stage [ADR 0002](./docs/adrs/0002-issue-agent-lifecycle.md) Issue Agent lifecycle:

| Stage   | Phase                                   | Summary                                                                                                                                        |
|---------|-----------------------------------------|------------------------------------------------------------------------------------------------------------------------------------------------|
| Stage 1 | Identify and claim work                 | Tier 1 resumes interrupted work; Tier 2 claims green peer `needs-review` PRs; Tier 3 claims eligible backlog issues under CONWIP and lock.     |
| Stage 2 | Assess readiness                        | Evaluates `ready`, `needs_clarification`, `already_resolved`, or `too_complex` against a clean `origin/main` worktree.                         |
| Stage 3 | Implement and open PR                   | Implements in an isolated `issue/<n>-<slug>` worktree, enforces `checks.local_command`, pushes, opens PR with `needs-review`, updates backlog. |
| Stage 4 | Peer code review                        | Runs read-only cross-model review at exact `headRefOid` with `origin/main` `scoped_guides`, posting `commit_id`-pinned reviews.                |
| Stage 5 | PR convergence loop                     | Addresses review threads (5a), attributes/fixes CI failures (5b), syncs `origin/main` conflicts (5c), and escalates on exhausted limits.       |
| Stage 6 | Merge, human gate, and backlog complete | Enforces `merge.require_human_paths` / `require-human-merge` gates; otherwise merges, closes issue, and unblocks backlog prerequisites.        |
| Stage 7 | Follow-up discovery and cleanup         | Runs read-only `followup` session to file `needs-triage` follow-ups, emits `issue.completed`, and removes local worktrees and branches.        |

## Contributing and development

Fabrica is organized as a 10-crate Cargo workspace ([Cargo.toml](./Cargo.toml)). Implement changes on a feature branch, validate with `./tools/check`, and submit pull requests with `./tools/pr`. See the [Development Guide](./docs/development.md) for Dev Container setup and crate boundaries.

## Documentation map

| Document                                                        | Purpose                                                                                             |
|-----------------------------------------------------------------|-----------------------------------------------------------------------------------------------------|
| [Fabrica CLI Reference](./docs/cli.md)                          | Canonical reference for `fabrica` subcommands, precedence rules, environment overrides, and exits   |
| [Operations and Multi-Agent Pool Runbook](./docs/operations.md) | `COPILOT_HOME` setup, pool sizing, read-only App setup, container egress, and two-agent E2E testing |
| [Development Guide](./docs/development.md)                      | Dev Container setup, 10-crate Cargo workspace layout, and validation workflow                       |
| [Architecture Decision Records](./docs/adrs/README.md)          | Accepted architectural decisions, trade-offs, and governed subsystems                               |
| [Fabrica Tools](./tools/README.md)                              | Repository shell scripts (`cli`, `run-agent`, `check`, `pr`, `backlog-lock`, `setup`)               |
| [AGENTS.md](./AGENTS.md)                                        | Repository map and working conventions for coding agents                                            |
