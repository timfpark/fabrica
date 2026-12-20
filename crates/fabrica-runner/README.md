---
title: fabrica-runner
description: Binary crate providing the fabrica CLI entrypoint, configuration composition, and startup diagnostics
author: Tim Park
ms.date: 2026-12-18
ms.topic: reference
keywords:
  - rust
  - binary
  - cli
  - fabrica-runner
estimated_reading_time: 1
---

## Overview

* **Crate kind:** Binary (binary only — exposes no library target)
* **Workspace dependencies:** `fabrica-core`, `fabrica-git`, `fabrica-github`, `fabrica-observability`, `fabrica-copilot`, `fabrica-agent`, `fabrica-stage-decomposition`

`fabrica-runner` builds the `fabrica` executable and owns CLI argument parsing, environment/config composition, signal setup, and startup health diagnostics (see the canonical [Fabrica CLI Reference](../../docs/cli.md)):

* `fabrica doctor`: Validates tool versions (`git`, `gh`, `copilot`), `copilot --help` flags (including `--context` and `--reasoning-effort` when configured), decoupled auth and `settings.json`, read-only GitHub credentials, `.fabrica/config.yml` precedence and `runner.min_version`, cross-model diversity, ADR 0016 `[bot]` trusted peer allowlist warnings, target repository, central Backlog Issue discovery, and ADR 0019 `blocked_by` work-graph capability probing (exiting `1` on unsupported `native`, or warning with `backlog.capability_unavailable` and falling back to `table` under `merged`) without exposing secrets.
  * Online `doctor` and `run` preflight enforce ADR 0021 `rulesets_audit` on GitHub's default branch (exit `1` on missing or incompatible active protections), inspect visible repository and inherited Rulesets, and warn about agent App `administration: write`. `doctor --offline` checks local configuration and tools only.
  * The `merge_policy` check rejects unsupported [delivery and branch update policies](../../docs/cli.md#merge-delivery-commit-strategy-and-branch-updates) even offline. Reloading the authoritative default branch replaces the bootstrap result. Online `delivery_capabilities` verifies GitHub support and actor grants against the same effective rules as `rulesets_audit`.
  * `backlog_conflict_policy` reports the [effective backlog preference](../../docs/cli.md#backlog-conflict-policy) or warns when the backend requires human priority. It does not enable reordered claims.
  * The [advisory Rust verifier](../../docs/cli.md#advisory-rust-regression-verification) adds a `cargo-nextest` version check only when enabled.
* `fabrica render-prompt`: Renders synthetic issue and PR text with guides and prompt overrides from `origin/<default>` (`--source origin`, the default). The [non-production previews](../../docs/cli.md#preview-an-unmerged-guide) use worktree guides and ADRs: `--source worktree` includes local replacements and appends, while `--fixture` supplies JSON issue text and uses built-in templates only. Both keep diagnostics on stderr. Neither changes `fabrica run`.
  * `decomposition` and `decomposition_critique` previews use the configured child bounds. Preflight warns when enabled critique and drafting resolve to the same model family.
* `fabrica run`: Runs startup preflight checks (exit `1` on failure), acquires the same-host advisory lock and default-enabled cross-host `(repo, agent)` lease (exit `78` on a live duplicate), reaps stale dead-PID worktrees, validates worktree placement, wires `SIGTERM`/`SIGINT` shutdown, composes Git/GitHub/observability (`TelemetryShipper` and `HeartbeatReporter` when `FABRICA_TELEMETRY_API_URL` is configured)/Copilot/agent adapters, supports `--exit-on-main-update` (exiting with code `75` at safe boundaries when `origin/main` advances), emits `runner.started`, and executes the deterministic Stages 1–7 Issue Agent loop (`--once` or continuous polling).
  * `run_session` maps the existing flags to `delivery::Mode` and passes the composed runner to [`runner::delivery::run`](../fabrica-agent/src/runner/delivery.rs). The agent decides when to poll, wait or exit. The binary maps the result to the process exit code.
  * The existing host lock metadata preserves the [pending delivery](../../docs/operations.md#pending-pr-index) poll deadline across same-host restarts. GitHub remains authoritative for every operation and checkpoint.
  * The heartbeat reporter receives the same embedded Git SHA as `fabrica version` and the selected [update mode](../../docs/operations.md#verify-runner-revisions-in-fleet), not a checkout or fetch baseline.
  * [Idle discovery](../../docs/cli.md#idle-discovery-wakeups) and [watched-head CI wakeups](../../docs/cli.md#watched-head-ci-wakeups) are opt-in for continuous runs. `--wakeup-url` pins the private HTTPS origin independently of telemetry shipping. Only the subscription receives the separate `FABRICA_TELEMETRY_READ_TOKEN`. The runner drops the receiver and joins the worker on exit.
  * The [polling parity rehearsal](tests/support/webhook_parity.rs) composes the runner with the signed telemetry router, SQLite and private SSE frames, comparing peer claims and CI decisions through a reserved-path handoff.
  * Both decomposition triggers share one [split planner](../fabrica-stage-decomposition/README.md) through `RunnerPorts::decomposition_planner`. The [composition test](tests/agent_mvp.rs) exercises a revision, checkout reuse and a single proposal handoff.
  * The same GitHub client supplies [background PR observation and opt-in author promotion](../../docs/cli.md#background-pr-observation). The agent joins its worker before the binary stops heartbeats and releases the lease and local lock. The [paused-clock rehearsal](tests/support/reconciliation.rs) exercises this client with synthetic GitHub responses and a busy foreground stage.
* `fabrica onboard`: Confirms the checkout and human operator, previews [native upgrades](../../docs/operations.md#upgrade-an-existing-repository) against the GitHub default branch and prompts for missing setup decisions. Separate confirmation applies repository setup and opens or resumes a review PR. After merge it offers a separately confirmed `blocked_by` backfill for eligible Backlog Issues, verifies ownership and active rules, reports drift, displays manual Ruleset upgrade steps on drift and asks a human administrator before creating missing protection. It offers named selection from a shared or repository pool and requests separate consent for missing App setup. After rechecking governance and the Backlog pin, it validates the issue body with the runner's ADR 0004 parser and runs online doctor against the merged configuration for every selected identity. Only a complete pass prints the Backlog link and isolated launch blocks with selected-peer trust. It never merges, signs into Copilot, starts agents or queues work.
* `fabrica init`: Idempotently provisions coordination labels including the `fabrica:pending` PR index, the configured backlog, `.github/ISSUE_TEMPLATE/`, and starter `.fabrica/config.yml`. Preview and apply use local backlog settings only when the checkout's origin matches the target repository.
  * `--print-ruleset` emits the configured `fabrica-default-branch` recipe without side effects. `--provision-ruleset` adds operator-only creation or replacement, including dry-run planning and per-item failure reporting.
* `fabrica pool`: Manages per-agent GitHub App identity pools and the shared read-only context App (`roster`, `provision`, `status`, `mint`, `env`) per ADR 0006.
  * `pool provision` accepts [paired webhook flags](../../docs/cli.md#fabrica-pool) for a new shared read-only App. The secret file is an operator output, not a runner setting. Neither onboarding nor runner startup requires a receiver.
* `fabrica backlog`: [Read-only capacity and human unblock scenarios](../../docs/cli.md#fabrica-backlog-capacity) (`capacity`), [manual ADR 0004 leases](../../docs/cli.md#fabrica-backlog-lock) (`lock`) and ADR 0019 work-graph migration (`sync-dependencies [--apply]`).
* `fabrica version`: Prints SemVer, commit SHA, target triple, and supported schema versions.

`fabrica doctor` and `fabrica pool status` report `checks: write` for agent Apps and optional `statuses: read` for both agent and shared read-only Apps. Missing grants include an App permissions URL and installation upgrade instructions. `fabrica onboard` guides the [human approval steps](../../docs/operations.md#upgrade-existing-github-app-permissions) and reruns online doctor with fresh access on resume. With `checks.include_commit_statuses: false`, both diagnostic commands report that Commit Status polling is disabled instead of warning about missing `statuses: read`. `fabrica pool status --json` then omits `statuses_read` for both App roles. `checks.github_check_runs.mode` defaults to `auto` (warn); `off` skips the Checks diagnostic, and `enforce` exits `1` for missing `checks: write` or a `GH_TOKEN` runner before startup. Use `fabrica pool status --config <path>` to select a repository policy explicitly.

Regardless of those settings, `fabrica pool status` warns when an agent App has `administration: write`. The agent shows `[WARN]` unless verification failed (`[FAIL]`). The JSON report includes `administration_write: true` only for affected agents.

When `review.draft_pr_lifecycle` is enabled, `fabrica doctor` also warns if local workflows reference `ready_for_review` or `pull_request.draft`, which can duplicate CI runs or skip checks on Draft PRs.
