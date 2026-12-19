---
title: Fabrica Tools
description: Command-line scripts for provisioning, validating, and operating Fabrica repositories
author: Tim Park
ms.date: 2026-12-18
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

The `tools/` directory contains standalone shell scripts for local development, validation, and administering GitHub repositories managed by Fabrica. Repository interactions run through the `gh` CLI in accordance with [ADR 0001](../docs/adrs/0001-monorepo-structure.md) and [ADR 0002](../docs/adrs/0002-issue-agent-lifecycle.md). For the canonical `fabrica` CLI reference, see [docs/cli.md](../docs/cli.md).

## Available tools

Maintain the script inventory and usage examples here, not in `AGENTS.md`.
Follow the [tools guide](./AGENTS.md) for operating rules. In particular,
publishing with `tools/pr` is for interactive contributors, not managed stages.

| Role             | Tool                           | Purpose                                                                            |
|------------------|--------------------------------|------------------------------------------------------------------------------------|
| Development      | [cli](./cli)                   | Builds `fabrica` in Cargo release mode and runs it with forwarded CLI arguments    |
| Development      | [run-agent](./run-agent)       | Runs a local agent and rebuilds between phases when the default branch advances    |
| Development      | [start-api](./start-api)       | Builds the webapp and starts `fabrica-telemetry-api` using `pool.json` credentials |
| Development      | [start-webapp](./start-webapp) | Starts the Vite dev server for `webapp/` proxying `/v1` to `fabrica-telemetry-api` |
| Development      | [check](./check)               | Validates branch, commits, crate architecture, Markdown, ADRs, webapp, and Cargo   |
| Development      | [pr](./pr)                     | Runs checks, creates a Conventional Commit, pushes the branch, and opens a PR      |
| Admin / fallback | [backlog-lock](./backlog-lock) | Acquires, verifies, inspects, and releases the `refs/fabrica/locks/backlog` lease  |
| Admin / fallback | [setup](./setup)               | Zero-binary shell fallback to `fabrica init` for labels and Backlog Issue setup    |
| Deprecated       | [agent-pool](./agent-pool)     | Deprecated wrapper delegating to `fabrica pool` (or `./tools/cli pool`)            |

## `tools/setup`

`tools/setup` is the zero-binary shell fallback to [`fabrica init`](../docs/cli.md#fabrica-init). It idempotently provisions a GitHub repository resolved from the `origin` Git remote when the `fabrica` binary is unavailable:

1. Ensures the [ADR 0002](../docs/adrs/0002-issue-agent-lifecycle.md) coordination labels and [ADR 0023](../docs/adrs/0023-native-merge-and-branch-updates.md) pending PR index exist without overwriting existing labels. Creating `fabrica:pending` does not enable delegated delivery, and creating `needs-decomposition` does not enable [split proposals](../docs/operations.md#approve-a-proposed-split).
2. Creates a pinned central `Backlog` issue with an empty prioritized work-item table matching the schema defined in [ADR 0001](../docs/adrs/0001-monorepo-structure.md), [ADR 0002](../docs/adrs/0002-issue-agent-lifecycle.md), and [ADR 0004](../docs/adrs/0004-backlog-schema-parser-and-lock-protocol.md).

If a single open `fabrica:backlog` issue already exists, the script leaves its contents untouched and pins it if needed. If multiple open `fabrica:backlog` issues exist, the script exits with an error instead of creating another duplicate. Repository-tracked configuration lives in [.fabrica/config.yml](../.fabrica/config.yml) and human-filed issue templates live in [.github/ISSUE_TEMPLATE/](../.github/ISSUE_TEMPLATE/).

### Coordination labels

| Label                 | Color     | Description                                                          |
|-----------------------|-----------|----------------------------------------------------------------------|
| `fabrica:backlog`     | `#1d76db` | Identifies the open central Backlog Issue                            |
| `fabrica:pending`     | `#0e8a16` | Indexes pull requests awaiting delivery reconciliation               |
| `needs-review`        | `#fbca04` | Pull request awaits Stage 4 peer review                              |
| `needs-clarification` | `#d93f0b` | Specification needs human answers or decomposition before claiming   |
| `needs-decomposition` | `#7057ff` | Request agent-assisted issue decomposition                           |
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

## `tools/agent-pool` (deprecated)

`tools/agent-pool` is a deprecated compatibility wrapper that prints a deprecation notice to `stderr` and delegates all arguments directly to `fabrica pool` (falling back to `./tools/cli pool` in a local checkout when `fabrica` is not on `PATH`). Invoke `fabrica pool` (or `./tools/cli pool`) directly instead; see the [`fabrica pool` CLI reference](../docs/cli.md#fabrica-pool) for all subcommands, flags, and examples.

## `tools/backlog-lock`

`tools/backlog-lock` deterministically manages the central Backlog Issue Git-ref lease (`refs/fabrica/locks/backlog`) per [ADR 0004](../docs/adrs/0004-backlog-schema-parser-and-lock-protocol.md):

* `status`: inspects current lock state (`unlocked`, `locked`, or `expired`), holder, metadata, and GitHub server-clock expiry without modifying GitHub.
* `acquire` (alias `lock`): creates a canonical ADR 0004 orphan lock commit reusing the default branch tree, atomically creates `refs/fabrica/locks/backlog`, applies equal-jitter exponential backoff on contention, cleans up expired locks using jittered SHA re-checks, and records the lock SHA in `<git-common-dir>/fabrica-backlog-lock.json`.
* `verify`: runs the ADR 0004 pre-write ownership and remaining-TTL fencing check (`object.sha == expected_sha` and `remaining_ttl >= --min-remaining-ttl`).
* `release` (alias `unlock`): performs safe SHA-checked release, deleting `refs/fabrica/locks/backlog` only when it still points to the expected lock commit SHA.
* `exec` (alias `with-lock`): acquires the lock, executes a command with matching `gh` auth and `FABRICA_BACKLOG_LOCK_*` environment variables, and always performs safe SHA-checked release on exit or interruption.

### Backlog lock prerequisites

* `bash`, `git` (when resolving the repository from a remote), `gh`, and `jq`
* A GitHub identity with `Contents: write` (for `refs/fabrica/locks/backlog`) and `Issues: write` (for Backlog Issue edits); pass `--gh-user <login>` (for example, `--gh-user timfpark`) or set `FABRICA_BACKLOG_GH_USER=<login>` to authenticate through a stored `gh` keyring profile when `GH_TOKEN` lacks `Issues: write`

### Backlog lock usage

For `acquire` and `exec`, `--purpose` accepts `claim`, `outcome`, `release`, `complete` (default), `decompose`, or `groom`.
Use `decompose` for issue splits and `groom` for backlog grooming. The dry-run preview and lock commit record the selected purpose.

```bash
# Inspect current lock state using the timfpark gh keyring profile
./tools/backlog-lock status --gh-user timfpark

# Preview lock acquisition without modifying GitHub
./tools/backlog-lock acquire --gh-user timfpark --purpose complete --issue 2 --dry-run

# Acquire, verify pre-write fencing, and safely release the lock
./tools/backlog-lock acquire --gh-user timfpark --purpose complete --issue 2
./tools/backlog-lock verify --gh-user timfpark
./tools/backlog-lock release --gh-user timfpark

# Run a Backlog Issue edit inside a lock with automatic SHA-checked release
./tools/backlog-lock exec --gh-user timfpark --purpose complete --issue 2 -- \
  gh issue edit 1 --body-file /tmp/backlog.md
```

## `tools/cli`

`tools/cli` runs `cargo build --release` in the Fabrica checkout so Rustup selects Fabrica's pinned toolchain even when the caller's repository pins a different version. It then runs `fabrica` in the caller's original working directory, forwarding all arguments and returning the CLI's exit status. Cargo writes build progress to `stderr`, keeping `stdout` clean for `--json` output.

The wrapper honors `CARGO_BUILD_TARGET` and `CARGO_TARGET_DIR`. Relative target directories are resolved from the caller's working directory. If the build fails, the wrapper returns Cargo's exit status without running an older binary.

### CLI prerequisites

* `bash`
* Rust toolchain (`cargo`) matching `rust-toolchain.toml`

### CLI usage

```bash
# Run startup health checks against the current repository
./tools/cli doctor

# Emit machine-readable JSON diagnostics
./tools/cli doctor --json

# Inspect CLI version or subcommand help
./tools/cli version
./tools/cli --help

# From the repository you want to onboard, inspect the options first
/path/to/fabrica/tools/cli onboard --help
```

## `tools/run-agent`

`tools/run-agent` supervises local agents from the fetched default branch (`origin/HEAD`, falling back to `main`). It never pulls into the contributor's checkout. Local commits, staged files and uncommitted edits stay in place, even on a feature branch or detached `HEAD`.

1. At startup and on restart, supervisors serialize fetch and build under `<git-common-dir>/fabrica-run-agent-update.lock`. Each fetch pins the selected branch to a commit. On a cache miss, Cargo builds in a clean, temporary detached worktree using that commit's pinned toolchain.
2. The supervisor checks `fabrica version` before publishing or reusing the immutable binary. It starts the agent in the caller's directory with the full commit as `--update-baseline-sha` and the Fabrica checkout as `--update-repo-dir`. `--once` skips update polling.
3. The agent checks for updates only between phases or idle polls. Exit `75` requests a fresh fetch; exit `78` stops without retry because another runner holds the identity. `SIGINT` and `SIGTERM` are forwarded to the child.

The automatic build directory is `<git-common-dir>/fabrica-run-agent`, or `$CARGO_TARGET_DIR/fabrica-run-agent` when set. Relative target paths resolve from the caller's directory. `CARGO_BUILD_TARGET` is honored. The supervisor keeps up to five release binaries under `fabrica-agent-bins/` there. `--no-pull` instead builds the local checkout using the original Cargo target and cache, stages dirty builds privately, and disables automatic updates.

### Migrating and verifying local supervisors

1. Let active work finish, stop the old supervisors with `SIGTERM` and wait for their children to exit. Run the updated script from a trusted Fabrica checkout (use a fresh clone if you have local edits). Keep the same working directory, agent identities and arguments. No reset, cache migration or lease deletion is needed. The first automatic build uses a separate cache.
2. Match the `Verified origin/main at <full-sha>: <path>` line to `Starting agent run` and run `"<path>" version` using that exact binary. Its commit must match the first 12 characters of the logged SHA. Compare the full SHA with `git ls-remote origin refs/heads/main` in the Fabrica checkout, substituting your branch as needed. A newer remote tip is picked up at the next safe boundary. The contributor's `HEAD` is not the running revision.
3. On fetch failure, check Git access and the selected branch with `git ls-remote`. On build failure, check the Cargo diagnostic, pinned toolchain and free disk space. The supervisor retries after `--retry-delay` without launching a fallback. Do not use `--no-pull` to recover an automatic fleet.

Build worktrees are removed after successful and failed builds. After a hard kill, stop all supervisors sharing the clone and check `git worktree list --porcelain`. For a confirmed abandoned, detached `fabrica-run-agent.<suffix>` under the temporary directory, inspect `git -C "<path>" status` and use `git worktree remove "<path>"` from the Fabrica checkout. Never force removal of an unfamiliar or modified tree. Leave agent task worktrees and the interactive checkout alone. See [ADR 0033](../docs/adrs/0033-isolated-supervisor-builds.md).

### Run-agent prerequisites

* `bash`, `git`, and Rust toolchain (`cargo`) matching `rust-toolchain.toml`
* Agent credentials either exported in the environment or loaded via `--agent <name>` (delegating to the freshly staged `fabrica` binary's `pool env` on each run so pooled credentials and telemetry settings stay current without relying on a global `fabrica` install on `PATH`)

### Run-agent usage

```bash
# Load a pooled agent identity and run with automatic main updates between phases
./tools/run-agent --agent beatriz --log-format pretty

# Run using credentials already exported in the current shell
eval "$(./tools/cli pool env --name alejandro)"
./tools/run-agent --log-format pretty

# Forward additional flags to `fabrica run`
./tools/run-agent --agent beatriz -- --repo owner/name --log-format json

# Develop from local files instead of the fetched branch (disables update restarts)
./tools/run-agent --agent beatriz --no-pull --log-format pretty
```

## `tools/start-api`

`tools/start-api` builds the embedded Observability Web UI (`webapp/dist/`) and starts `fabrica-telemetry-api` locally against SQLite using `pool.json` (`${XDG_CONFIG_HOME:-$HOME/.config}/fabrica/pools/shared/pool.json`) as the single mode-`0600` source of truth shared with `fabrica pool env` and `tools/run-agent`:

1. Resolves bind address (`--bind` > `FABRICA_TELEMETRY_BIND` > `pool.json` `telemetry.api_url` > `127.0.0.1:${FABRICA_TELEMETRY_PORT:-8090}`) and enforces loopback binding whenever `--allow-insecure-no-auth` is enabled.
2. Resolves the bearer ingest token (`FABRICA_TELEMETRY_INGEST_TOKEN` > `pool.json` `telemetry.ingest_token`) without exposing it in command-line arguments or logs. With `--init-pool`, idempotently generates a 32-byte hex token when absent and atomically persists the `telemetry` block in `pool.json` (mode `0600`).
3. Automatically loads `read_only_app` (`FABRICA_GITHUB_READ_APP_ID` + `FABRICA_GITHUB_READ_APP_KEY_FILE`) from `pool.json` for background GitHub timeline reconciliation unless `--no-github-sync` or explicit environment overrides are set.
4. Builds `webapp/dist/` (unless `--skip-webapp-build` or `--no-ui` is passed), builds `fabrica-telemetry-api` in Cargo release mode, and `exec`s the server directly so `SIGINT`/`SIGTERM` triggers graceful shutdown.

Cargo builds in the Fabrica checkout so Rustup selects Fabrica's pinned toolchain. The wrapper honors `CARGO_BUILD_TARGET` and resolves relative `CARGO_TARGET_DIR` paths from the caller's directory. The server starts in that same directory, so relative database paths keep their meaning. If the build fails, the wrapper returns Cargo's exit status without starting the server.

Press Ctrl+C or send `SIGTERM` to stop the API. It closes live event streams and exits as soon as requests drain and background cleanup finishes, with a five-second limit from the first signal. Press Ctrl+C again to exit immediately. A second signal or an expired deadline forces the API to exit with status `1` and prints the reason to stderr.

### Start-api prerequisites

* `bash`, `jq`, and Rust toolchain (`cargo`) matching `rust-toolchain.toml`
* Node.js matching `webapp/package.json` (`engines.node`) with `npm` (unless `--skip-webapp-build` or `--no-ui` is passed)
* `openssl` when initializing a new ingest token with `--init-pool`

### Start-api usage

```bash
# First-time local setup: generate ingest token in pool.json and start on 127.0.0.1:8090
./tools/start-api --init-pool

# Subsequent runs: reads bind URL, ingest token, and read-only App from pool.json
./tools/start-api

# Preview resolved configuration without modifying pool.json or starting the server
./tools/start-api --dry-run

# Reuse existing webapp/dist/ on a custom loopback port
./tools/start-api --bind 127.0.0.1:8095 --skip-webapp-build
```

## `tools/start-webapp`

`tools/start-webapp` starts the [webapp/](../webapp/README.md) Vite dev server on `http://127.0.0.1:5180` with hot module reload and same-origin `/v1` proxying (REST JSON and SSE) pointed at your local `fabrica-telemetry-api`:

1. Resolves the telemetry API loopback port with precedence `--api-port` > `FABRICA_TELEMETRY_PORT` > `FABRICA_TELEMETRY_BIND` > `FABRICA_TELEMETRY_API_URL` > `pool.json` `telemetry.api_url` > `8090` (matching `tools/start-api`).
2. Runs a non-blocking `/v1/health` probe against the resolved API target and logs a warning if `fabrica-telemetry-api` is not yet reachable.
3. Ensures `webapp/node_modules` is installed (`npm ci` when absent) and `exec`s `npm run dev` with `FABRICA_TELEMETRY_PORT` exported.

When iterating on the UI with `tools/start-webapp`, you can run `./tools/start-api --skip-webapp-build` (or `--no-ui`) in another terminal so API restarts skip the production bundle build.

### Start-webapp prerequisites

* `bash` and Node.js matching `webapp/package.json` (`engines.node`) with `npm`
* `jq` (when reading `telemetry.api_url` from `pool.json`)

### Start-webapp usage

```bash
# Start Vite dev server proxying /v1 to the telemetry API configured in pool.json
./tools/start-webapp

# Target a custom API port and open the browser automatically
./tools/start-webapp --api-port 8095 --open

# Preview resolved proxy target and Vite command without starting the server
./tools/start-webapp --dry-run
```

## `tools/check`

`tools/check` runs deterministic validation checks across the repository before committing or opening a pull request:

1. Verifies the repository is on a non-default feature branch rather than `main`, `master`, or a detached `HEAD` (skipped when `--allow-default-branch` is passed or `GITHUB_ACTIONS=true`).
2. Validates that non-merge commits on the current branch ahead of the base branch use Conventional Commits subject formatting (`<type>[(<scope>)][!]: <description>`, at most 100 characters).
3. Uses `cargo metadata --no-deps --format-version 1` when `Cargo.toml` is present, even with `--skip-rust` unless explicit Markdown paths are passed. This does not compile Rust.
   * Enforces [ADR 0012](../docs/adrs/0012-rust-workspace-crate-architecture-and-testing.md) by checking `package.metadata.fabrica.kind`, library and binary targets, and workspace dependencies across all dependency tables, including target-specific ones.
   * Requires a `README.md` beside each workspace member's manifest, including members Cargo resolves through globs and implicit in-tree path dependencies.
4. Checks YAML frontmatter delimiters, required fields, and `ms.date` ISO 8601 formatting across repository Markdown files.
5. Runs a pinned version of `markdownlint-cli2` with `.markdownlint.json` and the [relative-link rule](./tests/links.markdownlint-cli2.cjs).
   * Checks that inline links to relative files and directories exist on disk, resolving paths from the linking file without query strings or fragments. Errors identify the source file, line and destination.
   * The rule skips code, HTML comments, fragment-only links, absolute paths and external URLs. It does not check heading names or make network requests.
6. Checks that every Git-tracked `AGENTS.md` in the working tree has **fewer than 300 lines** on full-repository runs, including `--skip-rust --skip-webapp`. Frontmatter, blank lines and an unterminated final line all count.
7. Validates ADR structural integrity in `docs/adrs/` (runs on full-repository checks, under `--skip-rust` / `--skip-webapp`, and when explicit path arguments target `docs/adrs/`):
   * **Unique 4-digit ADR numbers:** every `docs/adrs/[0-9][0-9][0-9][0-9]-*.md` file has a unique `NNNN` prefix.
   * **Filename-to-frontmatter title parity:** each ADR's YAML `title` starts with `ADR NNNN:` matching its filename prefix.
   * **Decision summary:** each ADR has a `## Decision summary` section with content before the next top-level or second-level heading or the end of the file. HTML comments and fenced code do not count as headings or content.
   * **1:1 `docs/adrs/README.md` index parity:** every ADR file appears exactly once in the `## Records` table with a matching `[NNNN](./NNNN-slug.md)` link, and every index link targets an existing file. `ADR` must be the first column. `Subsystems` and `Status` can appear in either order anywhere after it. Each required header must occur exactly once. Escaped pipes (`\|`) stay inside their cells.
   * **Subsystem parity:** the ADR's nonempty YAML `subsystems` list and the `Subsystems` cell in its index row must contain the same tags, in any order. Each block list item or quoted flow list item is one tag, even if it contains a comma. Errors identify missing and unexpected tags.
   * **Valid relative ADR links:** every `./NNNN-*.md` link across `docs/adrs/*.md` (including `Status` amendment cross-links) resolves to an existing file in `docs/adrs/`.
8. Runs executable tool self-test scripts in `tools/tests/*.sh` covering guides, relative Markdown links, workspace READMEs, ADR integrity, crate architecture, backlog lock purposes, Rust command selection and launcher builds (skipped when explicit Markdown path arguments are passed).
9. Runs `webapp/` validation checks (`npm ci`, `npm run api:check`, `npm run format:check`, `npm run lint`, `npm run typecheck`, `npm run test`, and `npm run build`) when `webapp/package.json` is present so `webapp/dist/` is generated before Rust embedding (skipped when `--skip-webapp` or explicit Markdown path arguments are passed).
10. Runs Rust checks when `Cargo.toml` is present, unless `--skip-rust` or explicit Markdown paths are passed:
    * Checks formatting with `cargo fmt --all -- --check`.
    * Runs `cargo check --locked -p fabrica-core --all-targets` once in both full and headless modes. This separate invocation type-checks core and its tests without features enabled by other workspace members. On macOS arm64 with Cargo 1.100.0, it took 9.20 s on the first run and 0.15 s on an unchanged incremental run (wall time).
    * Runs `cargo build --workspace --locked`, `cargo clippy --workspace --all-targets --locked -- -D warnings`, and `cargo test --workspace --locked`. Only these workspace commands add `--no-default-features` when `--skip-webapp` is set and `webapp/dist/index.html` is absent.

If the standalone check fails but the workspace passes, look for features Cargo unified across crates. For example, `E0599` on `Utc::now()` means core lacks Chrono's `clock` feature. Use a fixed timestamp in tests. For unresolved `utoipa` references, guard schema code with the `openapi` feature.

### Check prerequisites

* `bash` and `git`
* Node.js matching `webapp/package.json` (`engines.node`) with `npm` and `npx` (Node.js is required for crate architecture even with `--skip-webapp`)
* Rust toolchain matching `rust-toolchain.toml` (`cargo` for crate architecture, plus `rustfmt` and `clippy` unless `--skip-rust` is passed)

### Check usage

```bash
# Validate the entire repository on your feature branch
./tools/check

# Validate specific Markdown files or directories
./tools/check README.md docs/

# Run the metadata-only lane, including crate architecture, without Rust or webapp builds
./tools/check --skip-rust --skip-webapp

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
