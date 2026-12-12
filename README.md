---
title: Fabrica
description: GitHub-native software factory infrastructure enabling multiple GitHub Copilot CLI agents to take prioritized issues from backlog to merged on main
author: Tim Park
ms.date: 2026-12-11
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

Fabrica is a GitHub-native "software factory" runner that enables multiple GitHub Copilot CLI Issue Agents to take prioritized GitHub Issues from a central Backlog Issue through readiness assessment, implementation in isolated Git worktrees, deterministic local verification, pull request creation, cross-model peer code review, bounded PR convergence, automated merging with reserved-path human gates, backlog unblocking, and follow-up discovery — coordinating solely through standard GitHub primitives (`Issues`, `Pull Requests`, `Reviews`, `Actions`, and an atomic Git-ref lock).

## Goals

* Maximize native GitHub and GitHub Copilot capabilities instead of introducing bespoke coordination servers.
* Track prioritized work in a pinned central GitHub Backlog Issue, updated directly by Issue Agents under an atomic short-TTL Git-ref lock (`refs/fabrica/locks/backlog`) so concurrent agents never overwrite each other's changes.
* Decouple GitHub Copilot CLI authentication from per-agent repository actor tokens (`GH_TOKEN`), keeping write tokens unreachable from Copilot subprocesses while supporting optional short-lived read-only GitHub App credentials for live `gh` reads inside stages.
* Run the exact same deterministic local validation gate (`checks.local_command`) before pushing that human contributors run locally.
* Maximize observability and metrics over this whole process for comprehensive understanding about what is happening.

## Installing Fabrica

Tagged releases (`vX.Y.Z`) publish cross-platform static `fabrica` binaries (`linux-x86_64`, `linux-aarch64`, `darwin-arm64`, `darwin-x86_64` with `.sha256` checksums and build provenance attestations) on GitHub Releases and multi-arch `ghcr.io/<owner>/fabrica-agent` OCI images (`linux/amd64`, `linux/arm64`) built from [deploy/Dockerfile](./deploy/Dockerfile) via [.github/workflows/release.yml](./.github/workflows/release.yml). You can also install `fabrica` directly from source:

### Prerequisites

* `git >= 2.38`
* `gh >= 2.50` (GitHub CLI)
* `copilot >= 1.0.0` (GitHub Copilot CLI)
* Stable Rust toolchain (see [rust-toolchain.toml](./rust-toolchain.toml)) when building `fabrica` from source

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

### 1. Provision labels, Backlog Issue, templates, and starter config

Run `fabrica init` inside a local clone of the target repository (preview first with `--dry-run`):

```bash
fabrica init --repo <owner>/<repo> --dry-run
fabrica init --repo <owner>/<repo>
```

`fabrica init` idempotently provisions:

* All seven ADR 0002 coordination labels (`fabrica:backlog`, `needs-review`, `needs-clarification`, `needs-human`, `needs-triage`, `require-human-merge`, `blocked`).
* A pinned central Backlog Issue (`fabrica:backlog`) with the canonical six-column Markdown table (`#`, `Work item`, `Subsystems`, `Owner`, `Outcome`, `Prerequisite`).
* Starter `.fabrica/config.yml` (`version: 1`) and `.github/ISSUE_TEMPLATE/` forms defaulting new human issues to `needs-triage` (from [crates/fabrica-core/templates/](./crates/fabrica-core/templates/), preserving any existing files without overwriting).

*(For zero-binary GitHub label/Backlog bootstrap inside this repository, `./tools/setup` remains available.)*

### 2. Commit repository configuration on `main`

Review and commit the generated `.fabrica/config.yml` and `.github/ISSUE_TEMPLATE/` files on `main` (Fabrica reads `.fabrica/config.yml` and `.fabrica/prompts/` exclusively from `origin/main` so feature branches cannot tamper with agent settings):

* **`.fabrica/config.yml`** (`version: 1`) — set `checks.local_command` to your repository's canonical local verification command (for example `./tools/check`, or `null` to disable), tune `limits.max_active_backlog_items`, and configure independent model families for `models.default` / `models.implementation` vs `models.review`.
* **`AGENTS.md`** (and optional `.fabrica/prompts/<stage>.append.md`) — repository coding standards and instructions loaded by Copilot CLI stages.

To queue work for agents, triage an issue (remove `needs-triage`) and add a row to the central Backlog Issue table with an empty `Owner` cell and `None` (or `#<prereq>`) in `Prerequisite`.

### 3. Configure decoupled identities and pool topology

Fabrica strictly separates GitHub Copilot CLI authentication from per-agent repository actor identities (`GH_TOKEN`):

1. **Authenticate GitHub Copilot CLI in a dedicated `COPILOT_HOME` (or via `COPILOT_GITHUB_TOKEN`):** Fabrica never reads or modifies your personal `~/.copilot` directory so unattended agent runs stay isolated from your interactive sessions, trusted folders, and sandbox auth preferences.

   **Interactive host setup (one-time per dedicated directory):** Create an isolated `COPILOT_HOME`, disable sandbox token forwarding in `$COPILOT_HOME/settings.json` per [ADR 0003](./docs/adrs/0003-stage-prompts-contracts-observability.md) (required when `copilot.sandbox: true`, the default in the [starter config](./crates/fabrica-core/templates/config.yml) and this repository's [.fabrica/config.yml](./.fabrica/config.yml)), and authenticate it:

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
   env -u COPILOT_GITHUB_TOKEN -u GH_TOKEN -u GITHUB_TOKEN copilot
   ```

   Inside the Copilot session, run `/login` to choose and authenticate the GitHub account holding Copilot access, then exit (`/exit`). Keep `export COPILOT_HOME="$HOME/.copilot-fabrica"` set in your shell profile or service environment whenever you run `fabrica doctor` or `fabrica run`.

   **Headless / container alternative:** Skip `COPILOT_HOME` and export a fine-grained PAT with **Copilot Requests** permission (distinct from `GH_TOKEN`):

   ```bash
   export COPILOT_GITHUB_TOKEN="<copilot-requests-token>"
   ```

   In token mode without `COPILOT_HOME`, Fabrica automatically provisions an ephemeral per-stage `COPILOT_HOME` with sandbox auth forwarding disabled.

2. **Provision and size your agent identity pool:** Run a minimum of `review.required_approvals + 1` distinct actor identities (at least **2** when `review.required_approvals: 1`; recommended starter pool of **3–5** identities paired with `limits.max_active_backlog_items: 3`) so peers can review each other's PRs without self-approval conflicts.

   **Automated centralized GitHub App pool (recommended per [ADR 0006](./docs/adrs/0006-github-app-agent-identities.md)):** By default, `fabrica pool` creates one reusable, repo-agnostic pool (`~/.config/fabrica/pools/shared/`, App prefix `<owner>-agent`) with Spanish alternating male/female A–Z write agent identities (`Alejandro`, `Beatriz`, `Carlos`, `Daniela`, `Eduardo`, ...) **plus one shared strictly read-only context App** (`<owner>-agent-readonly`, for live read-only `gh` queries inside Copilot stages) via GitHub's App Manifest flow, stores mode-`0400` private keys outside Git, verifies write and read-only installation permissions, and auto-refreshes single-repository-scoped 1-hour tokens at runtime.

   Preview the pool first (optional), then provision 4 agents (`Alejandro`, `Beatriz`, `Carlos`, `Daniela`) plus the shared read-only context App and install them on your target repository. Open each printed URL in a browser signed into the GitHub account that has **admin access to your target repository** (not a separate GitHub Copilot-only login):

   ```bash
   fabrica pool provision --count 4 --dry-run
   fabrica pool provision --count 4
   ```

   Verify the pool and load an agent's environment (including `FABRICA_GITHUB_READ_APP_ID` + `FABRICA_GITHUB_READ_APP_KEY_FILE`) for `fabrica doctor` / `fabrica run`:

   ```bash
   fabrica pool status
   eval "$(fabrica pool env --name alejandro)"
   ```

   To reuse the same centralized pool on another repository later (skipping App creation and simply adding the new repository to each existing App's installation):

   ```bash
   fabrica pool provision --repo <owner>/<other-repo> --count 4
   ```

   *(If you already provisioned an agent pool before read-only provisioning became default, add the shared read-only App anytime without touching existing agents via `fabrica pool provision --readonly-only`. Pass `--skip-readonly` if you prefer Copilot stages without live read-only `gh` access, or pass `--per-repo`—or custom `--prefix` and `--pool-dir` flags—for strict key and App isolation per repository in `~/.config/fabrica/pools/<owner>-<repo>/`. You can also preview names or add one agent anytime with `fabrica pool roster --count 6` or `fabrica pool provision --name eduardo`. In a local checkout without `fabrica` installed globally, substitute `./tools/cli pool`.)*

   **Manual machine-user / read-only token alternative:** If you prefer dedicated GitHub user accounts instead of GitHub Apps, export a per-agent fine-grained PAT (`GH_TOKEN`, never exposed to `copilot` subprocesses) with repository write permissions for Contents, Issues, Pull Requests, and Actions, and optionally supply a separate strictly read-only GitHub App ([deploy/github-app-manifest.readonly.json](./deploy/github-app-manifest.readonly.json)) or read-only fine-grained PAT (`FABRICA_GITHUB_READ_TOKEN`, `github_pat_`; classic `ghp_` and OAuth `gho_` tokens are rejected by `fabrica doctor`):

   ```bash
   export GH_TOKEN="<agent-role-token>"
   ```

   Ensure each agent's local clone uses an HTTPS `origin` remote (`https://github.com/<owner>/<repo>.git`) so the runner can push feature branches cleanly.

3. **Multi-agent container pools & egress sandboxing:** For unattended multi-agent deployments, run 1:1 container-per-identity pools using [deploy/compose.example.yml](./deploy/compose.example.yml) and [deploy/Dockerfile](./deploy/Dockerfile) with isolated `/work` volumes, non-root user `fabrica`, dropped capabilities, and egress firewall rules restricting outbound traffic to GitHub/Copilot/approved package registries while blocking `169.254.169.254`. See the [Operations and Multi-Agent Pool Runbook](./docs/operations.md) for complete deployment, toolchain layering (`FROM` / `COPY --from`), and two-agent bootstrap verification instructions.

## Running an Issue Agent

From a local clone of the target repository, run preflight diagnostics first without mutating GitHub:

```bash
fabrica doctor --log-format pretty
```

`fabrica doctor` validates tool versions (`git`, `gh`, `copilot`), required non-interactive Copilot CLI flags, decoupled auth and `settings.json`, optional read-only GitHub credentials, `.fabrica/config.yml` precedence (loaded from `origin/main`), target repository resolution, and central Backlog Issue discovery. You can also dry-run prompt rendering with `fabrica render-prompt --stage readiness --issue <n>`.

Once `fabrica doctor` passes, run a single poll/execution cycle or start the continuous polling loop:

```bash
# Execute a single Stage 1-7 poll/execution cycle and exit
fabrica run --once --log-format pretty

# Run continuously (polls on polling.interval_seconds; stops cleanly on SIGTERM/SIGINT)
fabrica run --log-format pretty
```

Common runtime overrides (CLI flags > environment variables > `.fabrica/config.yml` > defaults):

* `--repo <owner>/<repo>` / `FABRICA_REPO`: override the target repository.
* `--workdir <path>`: base directory for isolated Git worktrees (must sit outside the repository root and any trusted parent folder; defaults to `<temp_dir>/fabrica-worktrees`). Each agent namespaces its worktrees under `<workdir>/<sanitized-agent-login>/` and automatically reaps stale dead-PID Fabrica worktrees on startup and before worktree setup.
* `--model <model>` / `FABRICA_MODEL` / `FABRICA_MODEL_<STAGE>`: override Copilot models globally or per stage.
* `--max-credits-per-issue <n>` / `FABRICA_MAX_CREDITS_PER_ISSUE`: cap cumulative AI credits spent across all stages for one issue.
* `--log-format json|pretty`: emit ingestion-ready NDJSON (default) or human-readable logs to `stderr`.

### Lifecycle coverage (Stages 1–7)

Fabrica implements the full seven-stage [ADR 0002](./docs/adrs/0002-issue-agent-lifecycle.md) Issue Agent lifecycle:

* **Stage 1 (Identify and claim work):** Tier 1 resumes interrupted peer reviews, owned open issues without PRs, and actionable authored PRs (skipping authored PRs awaiting CI or peer review so authors can service peer reviews); Tier 2 claims green peer PRs carrying `needs-review` with `review.wait_for_ci`, `review.required_approvals`, stale-claim timeout takeover, and two-step PR assignee verification; Tier 3 enforces per-agent and repo-wide CONWIP/prerequisite rules with two-step issue claiming and locked Backlog updates.
* **Stage 2 (Assess readiness):** Evaluates `ready`, `needs_clarification`, `already_resolved`, and `too_complex` against a clean `origin/main` checkout.
* **Stage 3 (Implement and open PR):** Implements in an isolated `issue/<n>-<slug>` worktree, enforces the deterministic pre-push `checks.local_command` gate (with bounded local `ci_fix` retries), pushes the branch, opens a PR with `Closes #<n>`, runner-verified `## Validation`, and `needs-review`, and updates the Backlog Issue under lock.
* **Stage 4 (Peer code review):** Checks out the exact PR `headRefOid` into a detached temporary review worktree, runs a read-only `review` session with `--no-custom-instructions` and `origin/main` `scoped_guides`, discards stale reviews if the head moves, submits `commit_id`-pinned reviews via the GitHub Reviews API (folding out-of-diff and HTTP `422` findings into `## Findings`), manages multi-approval `needs-review` removal, and bounds terminal failures via `review_failure` attempt markers and `limits.max_review_failures`.
* **Stage 5 (PR convergence loop):** Reconstructs remote PR worktrees, addresses review feedback with independent Git commit verification and itemized thread replies (5a), watches and deterministically attributes CI failures across `pr_regression`, `inherited_from_main`, `infra_flake`, and `unknown` with `ci_fix` and `gh run rerun --failed` (5b), syncs behind/conflicted branches with `origin/main` and `conflict_resolution` (5c), gates every push on `checks.local_command`, derives retry counters and `limits.max_credits_per_issue` from GitHub state (honoring authorized human `needs-human` label-removal resets), and executes full Human Escalation on exceeded limits or unrecoverable failures.
* **Stage 6 (Merge, human reserved-path gate, and backlog completion):** Verifies `review.required_approvals` approvals, green CI, and clean mergeability; halts before merge when changed files match `merge.require_human_paths` (default `.fabrica/**`, `.github/workflows/**`) or when `require-human-merge` is applied (posting a merge-readiness summary, labeling both PR and issue `needs-human`, updating Backlog `Outcome` to `Ready for human merge: PR #<pr>`, and cleaning up the worktree); otherwise merges honoring `merge.strategy` and `merge.delete_branch`, emits `pr.merged`, confirms linked issue closure, and acquires `refs/fabrica/locks/backlog` to remove the completed row and unblock dependent `Prerequisite` cells (preserving malformed rows untouched with ADR 0004's 10-second retry fallback).
* **Stage 7 (Follow-up discovery and cleanup):** Runs a fresh read-only `followup` session over the closed issue, merged PR diff, review threads, and conflict notes; files `0..5` warranted `needs-triage` follow-ups (including `conventions` updates for `AGENTS.md` / `.fabrica/prompts/`) assigned to the resolved human owner without modifying the Backlog Issue; handles terminal validation failures gracefully; emits `issue.completed` with end-to-end lead/cycle times; and removes local Git worktrees and feature branches cleanly.

## Contributing and development

For contributing to Fabrica itself — including the Dev Container setup, full seven-crate Cargo workspace layout, `./tools/check`, and `./tools/pr` — see the [Development Guide](./docs/development.md), [Operations and Multi-Agent Pool Runbook](./docs/operations.md), and [AGENTS.md](./AGENTS.md).

## Architecture decisions

Architectural choices and accepted trade-offs are recorded in [docs/adrs/README.md](./docs/adrs/README.md):

* [ADR 0001: Monorepo Structure and Software Factory Foundations](./docs/adrs/0001-monorepo-structure.md)
* [ADR 0002: Issue Agent Core Lifecycle](./docs/adrs/0002-issue-agent-lifecycle.md)
* [ADR 0003: Stage Prompt Templates, Runner-Copilot Output Contracts, and Observability](./docs/adrs/0003-stage-prompts-contracts-observability.md)
* [ADR 0004: Backlog Issue Markdown Schema, Parser Tolerance, and Lock Protocol](./docs/adrs/0004-backlog-schema-parser-and-lock-protocol.md)
* [ADR 0005: Outer Runner Runtime, Packaging, and Downstream Repository Adoption](./docs/adrs/0005-outer-runner-runtime-packaging-and-adoption.md)
