---
title: Fabrica
description: GitHub-native software factory infrastructure enabling multiple GitHub Copilot CLI agents to take prioritized issues from backlog to merged on main
author: Tim Park
ms.date: 2026-12-10
ms.topic: overview
keywords:
  - software factory
  - github copilot cli
  - github issues
  - automation
  - devcontainer
estimated_reading_time: 3
---

## Overview

Fabrica is a GitHub-native "software factory" runner that enables multiple GitHub Copilot CLI Issue Agents to take prioritized GitHub Issues from a central Backlog Issue through readiness assessment, implementation in isolated Git worktrees, deterministic local verification, pull request creation, cross-model peer code review, and bounded PR convergence — coordinating solely through standard GitHub primitives (`Issues`, `Pull Requests`, `Reviews`, `Actions`, and an atomic Git-ref lock).

## Goals

* Maximize native GitHub and GitHub Copilot capabilities instead of introducing bespoke coordination servers.
* Track prioritized work in a pinned central GitHub Backlog Issue, updated directly by Issue Agents under an atomic short-TTL Git-ref lock (`refs/fabrica/locks/backlog`) so concurrent agents never overwrite each other's changes.
* Decouple GitHub Copilot CLI authentication from per-agent repository actor tokens (`GH_TOKEN`), keeping write tokens unreachable from Copilot subprocesses while supporting optional short-lived read-only GitHub App credentials for live `gh` reads inside stages.
* Run the exact same deterministic local validation gate (`checks.local_command`) before pushing that human contributors run locally.
* Maximize observability and metrics over this whole process for comprehensive understanding about what is happening.

## Installing Fabrica

Prebuilt release binaries and multi-arch `ghcr.io` container images ([ADR 0005](./docs/adrs/0005-outer-runner-runtime-packaging-and-adoption.md)) are planned; today, install `fabrica` from a local clone of this repository:

### Prerequisites

* `git >= 2.38`
* `gh >= 2.50` (GitHub CLI)
* `copilot >= 1.0.0` (GitHub Copilot CLI)
* Stable Rust toolchain (see [rust-toolchain.toml](./rust-toolchain.toml)) to build `fabrica` from source

### Build and install the CLI

```bash
git clone https://github.com/timfpark/fabrica.git
cd fabrica
cargo install --path crates/fabrica-runner --locked
fabrica version
```

*(If you are running directly out of a `fabrica` checkout without installing globally, you can substitute `./tools/cli` for `fabrica` in the commands below.)*

## Adopting Fabrica in a repository

Downstream repositories do not vendor Fabrica source code. Opt a repository into Fabrica in three steps:

### 1. Provision GitHub labels and the central Backlog Issue

Run `tools/setup` from your `fabrica` checkout against the target repository (preview first with `--dry-run`):

```bash
./tools/setup --repo <owner>/<repo> --dry-run
./tools/setup --repo <owner>/<repo>
```

This idempotently creates the ADR 0002 coordination labels (`fabrica:backlog`, `needs-review`, `needs-clarification`, `needs-human`, `needs-triage`, `require-human-merge`, `blocked`) and creates and pins the central Backlog Issue (`fabrica:backlog`) with the canonical six-column Markdown table (`#`, `Work item`, `Subsystems`, `Owner`, `Outcome`, `Prerequisite`).

### 2. Commit repository configuration on `main`

Add these lightweight declarative files to the target repository's `main` branch (Fabrica reads `.fabrica/config.yml` and `.fabrica/prompts/` exclusively from `origin/main` so feature branches cannot tamper with agent settings):

* **`.fabrica/config.yml`** (`version: 1`) — copy [.fabrica/config.yml](./.fabrica/config.yml) as a starter and set `checks.local_command` to your repository's canonical local verification command (or `null` to disable), plus your preferred stage models and limits.
* **`.github/ISSUE_TEMPLATE/`** — issue forms that default newly filed human issues to the `needs-triage` label (see [.github/ISSUE_TEMPLATE/](./.github/ISSUE_TEMPLATE/)).
* **`AGENTS.md`** (and optional `.fabrica/prompts/<stage>.append.md`) — repository coding standards and instructions loaded by Copilot CLI stages.

To queue work for agents, triage an issue (remove `needs-triage`) and add a row to the central Backlog Issue table with an empty `Owner` cell and `None` (or `#<prereq>`) in `Prerequisite`.

### 3. Configure decoupled identities

Fabrica strictly separates GitHub Copilot CLI authentication from the repository actor identity (`GH_TOKEN`):

1. **Use a dedicated `COPILOT_HOME` and authenticate GitHub Copilot CLI** (strongly recommended over sharing your personal `~/.copilot` directory so unattended agent runs stay isolated from your interactive sessions, trusted folders, and sandbox auth preferences). When running with `copilot.sandbox: true` (the default in [.fabrica/config.yml](./.fabrica/config.yml)), disable sandbox token forwarding in `$COPILOT_HOME/settings.json` per [ADR 0003](./docs/adrs/0003-stage-prompts-contracts-observability.md):

   ```bash
   export COPILOT_HOME="$HOME/.copilot-fabrica"
   mkdir -p "$COPILOT_HOME" && chmod 700 "$COPILOT_HOME"
   cat > "$COPILOT_HOME/settings.json" <<'EOF'
   {
     "sandbox": {
       "auth": {
         "gh": false,
         "git": false
       }
     }
   }
   EOF
   chmod 600 "$COPILOT_HOME/settings.json"
   ```

   Then authenticate that isolated `COPILOT_HOME` with the account holding Copilot access (`copilot /login` with `COPILOT_HOME` exported, or set `COPILOT_GITHUB_TOKEN` to a token distinct from `GH_TOKEN`). *(If you choose to reuse `~/.copilot` instead, add the `"sandbox"` block above to `~/.copilot/settings.json` alongside your existing keys; note that this also disables `gh`/`git` auth forwarding in your own interactive `copilot --sandbox` sessions.)*

2. **Provide a per-agent `GH_TOKEN`** distinct from your Copilot token, with repository permissions to read/write Issues, Pull Requests, Contents, and Actions (used by the outer runner for polling, `refs/fabrica/locks/backlog`, branch pushes, PR creation, `commit_id`-pinned peer reviews, failed workflow log inspection, and infra-flake reruns — never exposed to `copilot` subprocesses). Run at least `review.required_approvals + 1` distinct agent identities (for example, two agents when `review.required_approvals: 1`) so peers can review each other's PRs without self-approval conflicts:

   ```bash
   export GH_TOKEN="<agent-role-token>"
   ```

   Ensure the target repository's local clone uses an HTTPS `origin` remote (`https://github.com/<owner>/<repo>.git`) so the runner can push feature branches cleanly via `GH_TOKEN`.

3. *(Optional)* **Enable live read-only `gh` access inside Copilot stages** by supplying a separate read-only GitHub App (`FABRICA_GITHUB_READ_APP_ID` and `FABRICA_GITHUB_READ_APP_KEY_FILE`) or fine-grained PAT (`FABRICA_GITHUB_READ_TOKEN`, `github_pat_`) scoped strictly to read permissions. Classic (`ghp_`) and OAuth (`gho_`) tokens are rejected by `fabrica doctor`.

## Running an Issue Agent

From a local clone of the target repository, run preflight diagnostics first without mutating GitHub:

```bash
fabrica doctor --log-format pretty
```

`fabrica doctor` validates tool versions (`git`, `gh`, `copilot`), required non-interactive Copilot CLI flags, decoupled auth and `settings.json`, optional read-only GitHub credentials, `.fabrica/config.yml` precedence (loaded from `origin/main`), target repository resolution, and central Backlog Issue discovery. You can also dry-run prompt rendering with `fabrica render-prompt --stage readiness --issue <n>`.

Once `fabrica doctor` passes, run a single poll/execution cycle or start the continuous polling loop:

```bash
# Execute a single Stage 1-5 poll/execution cycle and exit
fabrica run --once --log-format pretty

# Run continuously (polls on polling.interval_seconds; stops cleanly on SIGTERM/SIGINT)
fabrica run --log-format pretty
```

Common runtime overrides (CLI flags > environment variables > `.fabrica/config.yml` > defaults):

* `--repo <owner>/<repo>` / `FABRICA_REPO`: override the target repository.
* `--workdir <path>`: base directory for isolated Git worktrees (must sit outside the repository root and any trusted parent folder; defaults to `<temp_dir>/fabrica-worktrees`).
* `--model <model>` / `FABRICA_MODEL` / `FABRICA_MODEL_<STAGE>`: override Copilot models globally or per stage.
* `--max-credits-per-issue <n>` / `FABRICA_MAX_CREDITS_PER_ISSUE`: cap cumulative AI credits spent across all stages for one issue.
* `--log-format json|pretty`: emit ingestion-ready NDJSON (default) or human-readable logs to `stderr`.

### Current lifecycle coverage

Fabrica currently runs **Stages 1–5** of [ADR 0002](./docs/adrs/0002-issue-agent-lifecycle.md):

* **Stage 1 (Identify and claim work):** Tier 1 resumes interrupted peer reviews, owned open issues without PRs, and actionable authored PRs (skipping authored PRs awaiting CI or peer review so authors can service peer reviews); Tier 2 claims green peer PRs carrying `needs-review` with `review.wait_for_ci`, `review.required_approvals`, stale-claim timeout takeover, and two-step PR assignee verification; Tier 3 enforces per-agent and repo-wide CONWIP/prerequisite rules with two-step issue claiming and locked Backlog updates.
* **Stage 2 (Assess readiness):** Evaluates `ready`, `needs_clarification`, `already_resolved`, and `too_complex` against a clean `origin/main` checkout.
* **Stage 3 (Implement and open PR):** Implements in an isolated `issue/<n>-<slug>` worktree, enforces the deterministic pre-push `checks.local_command` gate (with bounded local `ci_fix` retries), pushes the branch, opens a PR with `Closes #<n>`, runner-verified `## Validation`, and `needs-review`, and updates the Backlog Issue under lock.
* **Stage 4 (Peer code review):** Checks out the exact PR `headRefOid` into a detached temporary review worktree, runs a read-only `review` session with `--no-custom-instructions` and `origin/main` `scoped_guides`, discards stale reviews if the head moves, submits `commit_id`-pinned reviews via the GitHub Reviews API (folding out-of-diff and HTTP `422` findings into `## Findings`), manages multi-approval `needs-review` removal, and bounds terminal failures via `review_failure` attempt markers and `limits.max_review_failures`.
* **Stage 5 (PR convergence loop):** Reconstructs remote PR worktrees, addresses review feedback with independent Git commit verification and itemized thread replies (5a), watches and deterministically attributes CI failures across `pr_regression`, `inherited_from_main`, `infra_flake`, and `unknown` with `ci_fix` and `gh run rerun --failed` (5b), syncs behind/conflicted branches with `origin/main` and `conflict_resolution` (5c), gates every push on `checks.local_command`, derives retry counters and `limits.max_credits_per_issue` from GitHub state (honoring authorized human `needs-human` label-removal resets), and executes full Human Escalation on exceeded limits or unrecoverable failures.

Automated merging, reserved-path human merge handoffs, Backlog completion, and follow-up discovery/cleanup (**Stages 6–7**, `#13`) remain manual until `#13` lands.

## Contributing and development

For contributing to Fabrica itself — including the Dev Container setup, full seven-crate Cargo workspace layout, `./tools/check`, and `./tools/pr` — see the [Development Guide](./docs/development.md) and [AGENTS.md](./AGENTS.md).

## Architecture decisions

Architectural choices and accepted trade-offs are recorded in [docs/adrs/README.md](./docs/adrs/README.md):

* [ADR 0001: Monorepo Structure and Software Factory Foundations](./docs/adrs/0001-monorepo-structure.md)
* [ADR 0002: Issue Agent Core Lifecycle](./docs/adrs/0002-issue-agent-lifecycle.md)
* [ADR 0003: Stage Prompt Templates, Runner-Copilot Output Contracts, and Observability](./docs/adrs/0003-stage-prompts-contracts-observability.md)
* [ADR 0004: Backlog Issue Markdown Schema, Parser Tolerance, and Lock Protocol](./docs/adrs/0004-backlog-schema-parser-and-lock-protocol.md)
* [ADR 0005: Outer Runner Runtime, Packaging, and Downstream Repository Adoption](./docs/adrs/0005-outer-runner-runtime-packaging-and-adoption.md)
