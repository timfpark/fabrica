---
title: Fabrica Tools
description: Command-line scripts for provisioning, validating, and operating Fabrica repositories
author: Tim Park
ms.date: 2026-12-19
ms.topic: reference
keywords:
  - tools
  - onboarding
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
| Development      | [start-api](./start-api)       | Runs the telemetry API and UI with pool credentials and optional webhook defaults  |
| Development      | [start-caddy](./start-caddy)   | Proxies webhooks, private runner wakeups and the API-hosted dashboard              |
| Development      | [start-webapp](./start-webapp) | Starts the Vite dev server for `webapp/` proxying `/v1` to `fabrica-telemetry-api` |
| Development      | [check](./check)               | Validates branch, commits, crate architecture, Markdown, ADRs, webapp, and Cargo   |
| Development      | [pr](./pr)                     | Runs checks, creates a Conventional Commit, pushes the branch, and opens a PR      |

## Repository provisioning

The standalone shell bootstrap has been retired. It looked only for `fabrica:backlog` and could create a second backlog. From the target checkout, use [`fabrica onboard`](../docs/cli.md#fabrica-onboard) for guided setup and upgrades. Review the GitHub default branch and proposed changes before confirming writes. Merge any setup PR separately, then rerun to verify.

For a noninteractive preview, run [`fabrica init --dry-run`](../docs/cli.md#fabrica-init). **Do not substitute `fabrica init` in GitHub-only automation.** Applying it also creates missing local `.fabrica/config.yml` and `.github/ISSUE_TEMPLATE/` files. Check that the checkout's `origin` matches the target: `init` uses defaults if the checkout doesn't match or has no config.

Without an installed binary, use [`./tools/cli`](#toolscli) from a Fabrica checkout. For another repository, stay in its checkout and call the wrapper by path:

```bash
/path/to/fabrica/tools/cli onboard
/path/to/fabrica/tools/cli init --dry-run
```

For an existing Backlog Issue, check `backlog.issue` first, then `backlog.label`. Correct a missing or ambiguous target before proceeding. Only default discovery with no open `fabrica:backlog` match can create a new issue. With `backlog.backend: project_v2`, `init` skips the Markdown issue and `onboard` stops rather than switching backends.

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

## Pool command migration

Replace the removed `tools/agent-pool` in scripts and aliases with
[`fabrica pool`](../docs/cli.md#fabrica-pool) or `./tools/cli pool` from source.
Keep the same subcommand and flags. If your script sets `FABRICA_BIN`, invoke
that executable directly, for example `"$FABRICA_BIN" pool roster --json`.
Existing `pool.json` files and PEM keys need no migration.

## Backlog lock migration

Replace `./tools/backlog-lock` in scripts and shell aliases with [`fabrica backlog lock`](../docs/cli.md#fabrica-backlog-lock) or `./tools/cli backlog lock` from source. Keep the action and options, including `lock` (acquire), `unlock` (release) and `with-lock` (exec). The native CLI uses `gh` and the runner's lease implementation; no separate shell helper or `jq` is needed.

```bash
./tools/cli backlog lock status --repo timfpark/fabrica --gh-user timfpark
./tools/cli backlog lock acquire --repo timfpark/fabrica --gh-user timfpark --purpose groom --dry-run
```

Build first, before starting the short lease. Follow the [manual edit procedure](../docs/operations.md#manual-backlog-edits), including pre-write fencing and post-write verification.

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
* `jq` when using [local webhook defaults](#local-webhook-defaults)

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

### Automatic private wakeups

To opt in, add `"wakeup_url": "https://private.example:8443"` to your [local receiver configuration](#local-webhook-defaults). Use a trusted, private HTTPS origin for the wakeup stream, not the public webhook URL. Optionally add `"agent_log_format": "pretty"` or `"json"`; `--log-format` and `FABRICA_LOG_FORMAT` take precedence.

With the API and proxy running, `./tools/run-agent --agent alejandro` uses the current repository's `origin` (or `--repo`). On each launch, if the repository matches a receiver mapping, the supervisor supplies `--wakeup-url` and reads `read.token` for the runner only. `FABRICA_TELEMETRY_READ_TOKEN` overrides the file. The token grants API-wide read access; never store it in the JSON. Look for `Using private wakeups` and [verify the stream](../docs/operations.md#private-repository-wakeups).

The launcher keeps polling-only behavior when `wakeup_url` is absent, the repository is unlisted, or you pass `--no-receiver-config`. `--once` and runs without `--agent` skip these defaults. An explicit `--wakeup-url` also skips them: supply `FABRICA_TELEMETRY_READ_TOKEN` separately so the saved credential is never sent to a different host.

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

### Local webhook defaults

To reuse an [existing webhook setup](../docs/operations.md#optional-shared-app-webhook), create `start-api.json` in `${XDG_CONFIG_HOME:-$HOME/.config}/fabrica/receiver/` beside `read.token` (dashboard read bearer) and `github.key` (shared App webhook secret). Keep the directory private (`0700`) and the files owner-only (`0600`). Set the shared read-only App ID and `INSTALLATION_ID:REPOSITORY_ID:OWNER/NAME` mappings in the JSON. [Runner wakeups](#automatic-private-wakeups) are optional:

```json
{
  "webhook_app_id": 123,
  "webhook_repos": ["456:789:demo/widget"]
}
```

Run `./tools/start-api --dry-run` to check for `Receiver defaults` and `Read auth:     required`, then `./tools/start-api` to start. The launcher enables `--require-read-auth` and passes the read token to the API, not on the command line. `FABRICA_TELEMETRY_READ_TOKEN` overrides `read.token`. Forwarded API flags after `--` take precedence over [webhook environment variables](../docs/cli.md#telemetry-api-webhook-configuration), which override the local defaults. The API validates the webhook secret and recovery credentials at startup. The HTTPS proxy and GitHub App subscription remain separate.

Without `start-api.json`, or with `--no-receiver-config`, the launcher uses its original defaults (open loopback reads and polling unless explicitly configured). An invalid configuration or missing private read token stops startup rather than silently opening read access.

## `tools/start-caddy`

Run one foreground Caddy process alongside `./tools/start-api`. Install Caddy 2.11+ and `jq` on `PATH` (`brew install caddy jq` on macOS). Set up the [local webhook defaults](#local-webhook-defaults) and put a strong, single-line password in `dashboard.password` beside `read.token` (both mode `0600`). The launcher hashes the dashboard password at startup. It does not need the webhook secret.

```bash
./tools/start-caddy --dry-run  # Validate without listening
./tools/start-caddy
```

The [local Caddyfile](../deploy/Caddyfile.local) forwards to `127.0.0.1:8090`. Set `FABRICA_TELEMETRY_PORT` to match a different API port. Both launchers honor `FABRICA_TELEMETRY_READ_TOKEN` and `FABRICA_TELEMETRY_WEBHOOK_REPOS`. Restart both after changing the receiver settings. Stop any previous proxies on these ports before starting Caddy.

* `127.0.0.1:18091`: Only `POST /v1/webhooks/github`. This is the **only** listener to publish through public HTTPS (for example, Tailscale Funnel).
* `127.0.0.1:18092`: Private runner wakeup stream for the configured repositories. Use private HTTPS (for example, Tailscale Serve) and the runner's own read bearer.
* `http://127.0.0.1:18093`: Local dashboard. Sign in as `fabrica` with the dashboard password. Caddy supplies the API read bearer for dashboard queries; the API serves the UI.

The launcher does not configure HTTPS, Tailscale or GitHub. Keep the API private and follow the [webhook rollout checks](../docs/operations.md#webhook-rollout-and-rollback). Press Ctrl+C to stop all three proxy listeners without stopping the API.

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
