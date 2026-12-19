---
title: "ADR 0001: Monorepo Structure and Software Factory Foundations"
description: Foundational decisions for repository layout, GitHub Issues backlog coordination, per-role gh CLI authentication, and a lean development container
author: Tim Park
ms.date: 2026-12-13
ms.topic: concept
subsystems:
  - repo
  - backlog
  - devcontainer
keywords:
  - adr
  - monorepo
  - software factory
  - github copilot cli
  - github issues
  - devcontainer
estimated_reading_time: 8
---

## Decision summary

* Status: Accepted (2026-12-08); amended 2026-12-13 to codify the low-churn `AGENTS.md` hierarchy, `crates/<crate>/README.md` per-crate source-of-truth rule, reserved-path (`**/AGENTS.md`) hygiene, and canonical `docs/cli.md` CLI reference; amended 2026-12-14 by [ADR 0019](./0019-native-github-work-graph-and-backlog-backends.md) (retains the central Markdown Backlog Issue as the zero-config default while adopting native GitHub Sub-issues and `blocked_by` Issue Dependencies and authorizing optional organization-level Projects v2 as a `BacklogPort` backend)
* Subsystems: `repo`, `backlog`, `devcontainer`
* Fabrica starts as a minimal monorepo anchored by `docs/adrs/`, `.devcontainer/`, `README.md`, and `AGENTS.md`. New subsystem directories are introduced alongside the ADRs that govern them. As the repository grows, root `AGENTS.md` remains a concise, low-churn map paired with subsystem-level guides (`crates/AGENTS.md`, `docs/AGENTS.md`, `tools/AGENTS.md`, `webapp/AGENTS.md`), each Rust crate documents its responsibility and modules in `crates/<crate>/README.md` (deliberately avoiding per-crate `AGENTS.md` files so routine crate PRs do not trip `merge.require_human_paths` (`**/AGENTS.md`)), and `docs/cli.md` serves as the single canonical `fabrica` CLI reference.
* Work tracking uses GitHub Issues: individual work items live as GitHub Issues paired with a pinned central Backlog Issue holding human-maintained priority order, owners, and prerequisites. Issue Agents update central Backlog Issue rows directly under an atomic Git-ref lock (`refs/fabrica/locks/backlog`).
* Agents perform all repository interactions through the `gh` CLI using per-role or per-agent `GH_TOKEN` identities decoupled from GitHub Copilot CLI authentication.
* Development and containerized agent environments start from a lean `.devcontainer/` containing Git, `gh`, GitHub Copilot CLI (`copilot`), Node.js LTS, and core shell utilities, deferring application runtime stacks to a later ADR.

## Context

Fabrica provides reusable infrastructure for operating a "software factory" that downstream repositories can adopt. In this model, multiple GitHub Copilot CLI agents connect from client environments and collaborate against a repository much like human engineers: selecting prioritized issues from a backlog, coordinating through comments, opening pull requests, reviewing changes, monitoring GitHub Actions runs, and merging approved work onto `main`.

Two guiding principles shape the initial repository design:

* Prefer native GitHub and GitHub Copilot capabilities over bespoke coordination services, external databases, or custom trackers.
* Keep the repository structure minimal at inception so every added tool, workflow, or runtime earns its place through an explicit architectural decision.

## Decisions

### 1. Minimal monorepo layout and documentation spine

Fabrica lives in a single monorepo so documentation, development environments, reusable GitHub Actions workflows, Copilot customizations, and future orchestration components evolve and version together.

The initial repository layout contains four top-level elements:

| Path             | Purpose                                                               |
|------------------|-----------------------------------------------------------------------|
| `docs/adrs/`     | Architecture Decision Records and their index (`docs/adrs/README.md`) |
| `.devcontainer/` | Reproducible development and agent client container definition        |
| `README.md`      | Project overview, goals, and contributor onboarding                   |
| `AGENTS.md`      | Concise repository map and working rules for coding agents            |

Subsystems such as `.github/workflows/`, reusable Copilot agent definitions, and any orchestration CLI or SDK package are omitted until their designs are settled in follow-up ADRs. The plural `docs/adrs/` directory matches the existing ADR index and serves as the single canonical record log across all subsystems.

#### Low-churn `AGENTS.md` hierarchy and documentation boundaries

As subsequent ADRs introduce Rust workspace crates, repository scripts, documentation guides, and the observability web UI, repository guidance follows a tiered, low-churn hierarchy designed to prevent documentation drift and avoid unnecessarily triggering Stage 6 human merge gates ([ADR 0002](./0002-issue-agent-lifecycle.md)):

* **Concise root `AGENTS.md`:** Root `AGENTS.md` acts strictly as a low-churn repository map and cross-cutting operating contract (development workflow, reserved-path policy, ADR conventions, GitHub interactions, and backlog protocol). It links to subsystem guides and canonical reference docs rather than duplicating per-crate module lists, script inventories, or CLI flag tables.
* **Subsystem-level `AGENTS.md` guides and glob-scoped instructions:** Subdirectory guides live only at major subsystem boundaries (`crates/AGENTS.md`, `docs/AGENTS.md`, `tools/AGENTS.md`, and `webapp/AGENTS.md`), complemented by path-scoped `.github/instructions/*.instructions.md` files (such as `.github/instructions/rust.instructions.md`).
* **`crates/<crate>/README.md` as per-crate source of truth and reserved-path hygiene:** Because `.fabrica/config.yml` includes `**/AGENTS.md` in `merge.require_human_paths`, any pull request modifying an `AGENTS.md` file stops at the Stage 6 human merge gate (`needs-human`). Each Rust crate therefore documents its responsibility, crate kind, public modules, and capabilities in `crates/<crate>/README.md` as its single source of truth, and per-crate `AGENTS.md` files are intentionally avoided unless a crate develops sharp, non-obvious footguns. This keeps routine crate feature and bug-fix PRs autonomously mergeable while keeping crate documentation co-located with the code it describes.
* **Canonical `docs/cli.md` CLI reference:** All `fabrica` CLI subcommands, shared override flags, configuration precedence rules, environment variables, and exit codes live in [docs/cli.md](../cli.md) as the single authoritative reference, linked from `README.md`, `docs/AGENTS.md`, and `docs/operations.md` rather than duplicated across contributor and operator guides.

### 2. GitHub Issues backlog with locked direct updates

Backlog tracking stays inside GitHub Issues rather than repository-tracked markdown files or external tools. Work state is split across two complementary surfaces:

* Individual GitHub Issues act as the detailed record for each work item. Each issue holds the specification, subsystem labels, assignee (active claim), agent progress notes, clarification questions, and linked pull requests.
* A single pinned central Backlog Issue holds the prioritized work table, including an `Owner` column, status outcome, and prerequisites. Humans maintain row ordering and membership in this issue so any agent or contributor can read the full priority queue in one `gh issue view` call.

Issue Agents update central Backlog Issue rows directly when claiming, releasing, escalating, or closing work. Because the GitHub Issues API replaces issue bodies on a last-write-wins basis without compare-and-swap headers, every agent edit acquires an atomic short-TTL Git-ref lock (`refs/fabrica/locks/backlog`), applies a surgical row patch, and verifies the write before releasing the lock. [ADR 0002](./0002-issue-agent-lifecycle.md) defines the full claiming and locking protocol.

The central Backlog Issue table follows this structure, linking directly to GitHub Issues instead of repository markdown files:

```markdown
| #  | Work item                                | Subsystems       | Owner       | Outcome                                                                       | Prerequisite |
|----|------------------------------------------|------------------|-------------|-------------------------------------------------------------------------------|--------------|
| 84 | #84 Mutual fund NAV release verification | `service`, `cli` |             | Ready for implementation                                                      | None         |
| 85 | #85 Publish NAV verification metrics     | `service`        | `@agent-01` | In progress: PR #112 open                                                     | #84          |
```

### 3. GitHub CLI interface with decoupled per-role identities

Agents interact with GitHub exclusively through the `gh` CLI for creating and updating issues, posting notes, opening and reviewing pull requests, inspecting checks, and reading GitHub Actions workflow runs and logs.

Three technical requirements motivate this choice:

* GitHub Copilot CLI authentication requires a user-owned account with Copilot Requests permission, which cannot be granted directly to organization-owned GitHub Apps or shared bot identities. Using `gh` cleanly separates the identity that pays for and runs Copilot inference from the identity recorded as the author or reviewer on repository activity.
* GitHub blocks an account from approving its own pull request. Supplying distinct `GH_TOKEN` credentials per agent or role (such as implementer, reviewer, and coordinator) enables agents to open, review, request changes on, and approve pull requests under standard branch protection rules.
* Running `gh` commands (including `gh api` when needed) covers Issues, Pull Requests, Reviews, and Actions logs without inflating every agent prompt with large GitHub MCP tool schemas.

Every agent runtime injects its assigned repository identity via `GH_TOKEN` (or an isolated `gh` auth config) while keeping Copilot CLI credentials separate. No credentials or tokens are committed to the repository or baked into container images.

### 4. Lean devcontainer as the baseline factory environment

The `.devcontainer/` configuration defines the shared development environment for human contributors and containerized agent clients. It uses `mcr.microsoft.com/devcontainers/base:ubuntu-24.04` paired with official Dev Container Features and minimal OS packages:

* Git and core shell utilities (`jq`, `ripgrep`, `shellcheck`) for scripting, JSON parsing, and repository inspection
* GitHub CLI (`ghcr.io/devcontainers/features/github-cli:1`) for all GitHub platform interactions
* GitHub Copilot CLI (`ghcr.io/devcontainers/features/copilot-cli:1`) as the agent execution runtime
* Node.js LTS (`ghcr.io/devcontainers/features/node:1`) for documentation validation and lightweight tooling

Application language runtimes (such as TypeScript, Python, Go, or Rust) are intentionally omitted until a subsequent ADR establishes how downstream projects consume Fabrica and whether an orchestrator binary or package is needed.

## Alternatives considered

### Action-synced central Backlog Issue with read-only workers

Keeping worker agents read-only on the central Backlog Issue and running a GitHub Actions workflow to synchronize status from individual issues would avoid lock management. We rejected this option because maintaining a separate synchronization workflow increases setup overhead for adopting repositories and introduces eventual-consistency lag between claiming or closing an issue and the backlog table reflecting active owners and unblocked prerequisites. Similarly, allowing unlocked `gh issue edit --body` calls fails because the GitHub Issues API overwrites bodies on a last-write-wins basis. Guarding direct edits with an atomic Git-ref lock gives immediate consistency without concurrent overwrites.

### GitHub Projects v2 as the sole backlog store

GitHub Projects v2 supports atomic per-item field mutations, structured priority fields, and native board views through `gh project`. We deferred making Projects v2 the sole store because reading and reprioritizing a complete queue requires multi-step GraphQL or paginated CLI calls, extra token scopes (`project`), and per-organization project setup for adopting repositories. Projects v2 remains a compatible future overlay for cross-repository reporting.

### Repository-tracked markdown backlog files

Storing the backlog table and work items as markdown files in Git would provide version history and merge-conflict protection. We rejected this option because every status transition becomes a Git commit and push race against `main`, bypassing GitHub-native notifications, assignees, issue templates, and automatic pull request linking.

### Single shared bot identity or GitHub MCP for repository operations

Using one shared bot account simplifies credential management, while using GitHub MCP avoids shell invocations. We rejected a single shared identity because GitHub prevents self-approval of pull requests, breaking multi-agent review workflows under branch protection. We rejected GitHub MCP as the primary interface because it couples repository identity to the Copilot session and adds substantial tool-schema overhead to agent context.

### Pre-selecting an application language stack in the devcontainer

Adding a full language toolchain upfront would let contributors write service code immediately. We rejected this option because Fabrica's downstream delivery model (reusable workflows, Copilot plugins and instructions, or a standalone orchestrator) is not yet decided, and premature runtimes slow container builds without delivering value.

## Consequences

### Positive

* Concurrent agents can claim issues, update backlog ownership, unblock dependent rows, open pull requests, and trigger reviews immediately without clobbering the shared Backlog Issue or deploying a separate synchronization workflow.
* Humans retain a single scannable, editable priority table in a pinned GitHub Issue showing live ownership, outcomes, and prerequisites.
* Distinct `GH_TOKEN` identities per role let agents participate in realistic pull request review and approval workflows without conflating repository actors with the Copilot subscription holder.
* Contributors and agent clients share a fast, reproducible devcontainer with `git`, `gh`, and `copilot` ready on startup.

### Trade-offs and follow-up work

* Guarding direct Backlog Issue edits with an atomic Git-ref lock requires agents to hold `contents: write` permission and follow a strict markdown table schema with post-write verification.
* Per-role authentication requires provisioning and rotating multiple tokens or GitHub App installations in adopting repositories.
* Keeping the devcontainer minimal means adding a language runtime later will require a container rebuild once an implementation stack ADR lands.

## Follow-up decisions

Future ADRs will settle the remaining architectural boundaries:

* Issue Agent lifecycle, claiming protocol, Git-ref locking, and review/merge gate criteria (established in [ADR 0002](./0002-issue-agent-lifecycle.md))
* Backlog table schema, parser tolerance rules, and lock-lease edge-case handling (established in [ADR 0004](./0004-backlog-schema-parser-and-lock-protocol.md))
* Downstream consumption and packaging model (reusable GitHub Workflows, Copilot customization bundles, and any orchestrator runtime language) (established in [ADR 0005](./0005-outer-runner-runtime-packaging-and-adoption.md))
