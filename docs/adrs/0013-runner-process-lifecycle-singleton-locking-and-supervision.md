---
title: "ADR 0013: Runner Process Lifecycle, Singleton Instance Locking, Exit-Code Contract, and Self-Update Supervision"
description: Defines same-host and cross-host (repo, agent) runner singleton locking protocols, the canonical fabrica run exit-code contract, phase-boundary self-update supervision, and generalized credential-safe remote Git execution
author: Tim Park
ms.date: 2026-12-13
ms.topic: concept
subsystems:
  - agent
  - config
  - tools
keywords:
  - adr
  - runner lifecycle
  - instance lock
  - singleton lease
  - exit codes
  - self-update
  - supervision
  - git askpass
estimated_reading_time: 12
---

## Decision summary

* Status: Accepted (2026-12-13); amends [ADR 0002](./0002-issue-agent-lifecycle.md) (codifies runner startup singleton locking, canonical exit codes, and phase-boundary update exits), [ADR 0005](./0005-outer-runner-runtime-packaging-and-adoption.md) (codifies same-host and cross-host `(repo, agent)` singleton leases, phase-boundary self-updating, and `tools/run-agent` local supervision), and [ADR 0006](./0006-github-app-agent-identities.md) (generalizes ephemeral `GIT_ASKPASS` remote Git authentication across all `fetch` and `push` operations with per-operation token resolution and `update_repo_dir` credential isolation); clarified 2026-12-15: exit `1` applies to fatal backlog ([ADR 0019](./0019-native-github-work-graph-and-backlog-backends.md)), Checks API ([ADR 0020](./0020-native-github-checks-api-and-unified-ci-gating.md)), and governance ([ADR 0021](./0021-server-enforced-governance-rulesets-and-scoped-codeowners.md)) preflight failures; amended 2026-12-17 by [ADR 0026](./0026-concurrent-agent-execution-and-deterministic-reconciliation.md); amends [ADR 0004](./0004-backlog-schema-parser-and-lock-protocol.md) (2026-12-17, Option A runner leases); amended 2026-12-18 by [ADR 0033](./0033-isolated-supervisor-builds.md) (isolated supervisor builds).
* Subsystems: `agent`, `config`, `tools`
* Every `fabrica run` process enforces **two-layer `(repo, agent)` singleton protection** after preflight identity resolution and before touching worktrees, telemetry heartbeats, or GitHub state:
  * **Same-host layer (implemented):** an RAII OS advisory file lock (`std::fs::File::try_lock()`) keyed by normalized `(repo, agent)` under a user-scoped host lock directory (`FABRICA_INSTANCE_LOCK_DIR` > `XDG_RUNTIME_DIR` > `XDG_STATE_HOME` > `HOME/.local/state` > temp dir), storing JSON holder metadata (`pid`, `run_id`, `repo`, `agent`, `repo_root`, `started_at`), explicitly unlocking on `Drop` without unlinking the file, and automatically releasing on `SIGKILL`/`OOMKill`.
  * **Cross-host layer (settled for Issue #125):** a default-enabled (`locks.runner_lease_enabled: true`) short-TTL Git-ref lease in the target repository at `refs/fabrica/locks/runner/<sanitized-agent>-<fnv1a32>` using the [ADR 0004](./0004-backlog-schema-parser-and-lock-protocol.md) orphan-commit and GitHub HTTP `Date` server-clock protocol, renewed in a background Tokio task via non-force fast-forward `PATCH` (atomic compare-and-swap), released on every non-`SIGKILL` exit path (including fatal runtime errors and panics), immediately reclaimed on same-host restarts proven via the same-host lock file's previous `run_id`, and automatically recovered via a bounded liveness-checked expiry wait (`180s` default TTL) after container `OOMKill` or node loss. Both layers preserve concurrent execution of the same `agent` across different repositories and different agents against the same repository.
* `fabrica run` adheres to a **canonical four-code exit contract**: `0` (clean completion or `SIGTERM`/`SIGINT` shutdown), `1` (preflight, config, runtime, or lease-loss error), `75` (`UPDATE_AVAILABLE_EXIT_CODE` when `--exit-on-main-update` detects a remote default-branch advance at a safe phase/idle boundary), and `78` (`DUPLICATE_INSTANCE_EXIT_CODE` on same-host or cross-host singleton lock conflict, signaling supervisors to fail fast without retry).
* Phase-boundary self-updating (`--exit-on-main-update`, `--update-baseline-sha`, `--update-repo-dir`) checks the update repository's default branch only between completed cycles or idle polls, while `tools/run-agent` coordinates concurrent local agents via an atomic `<git-common-dir>/fabrica-run-agent-update.lock` directory lock, immutable per-SHA release binaries (`fabrica-<short_sha>`), dirty-tree cache-poisoning prevention (`fabrica-<short_sha>-dirty-<pid>`), and fail-fast handling of exit code `78`.
* All remote Git `fetch` and `push` operations in `crates/fabrica-git` execute through a single credential-safe layer enforcing `GIT_TERMINAL_PROMPT=0`, `COPILOT_*` environment scrubbing, ephemeral mode-`0700` `GIT_ASKPASS` with `credential.helper=""`, `SecretRedactor` stderr redaction, dynamic per-operation `GitTokenProvider` resolution, and strict credential isolation for distinct `--update-repo-dir` checkouts.

## Context

[ADR 0002](./0002-issue-agent-lifecycle.md), [ADR 0005](./0005-outer-runner-runtime-packaging-and-adoption.md), and [ADR 0006](./0006-github-app-agent-identities.md) established the seven-stage Issue Agent lifecycle, Rust outer runner, one-container-per-agent pool topology, and per-agent GitHub App identities. As Fabrica transitioned to continuous multi-agent operation across local developer hosts and containerized pools, four operational safety boundaries emerged across PRs `#85`, `#86`, `#122`, `#131`, and `#134`:

1. **Duplicate-identity collisions:** Running two `fabrica run` processes with the same `(repo, agent)` identity simultaneously causes destructive collisions on Backlog Issue claims (`Owner: @<agent>`), per-agent worktree directories (`<workdir>/<sanitized-agent-login>/`), Stage 4 `fabrica:review-claim` markers, and telemetry `agent_fleet_state` (`PRIMARY KEY (repo, agent)`). PR `#122` solved same-host collisions via an OS advisory file lock, while Issue `#125` requires an unambiguous cross-host distributed lease architecture for multi-container and multi-host deployments (Docker Compose, Kubernetes, Azure Container Apps, ECS, or separate VMs) whose local filesystems are isolated.
2. **Safe unattended binary upgrades:** Local multi-agent development pools need to pick up merged `origin/main` fixes automatically without interrupting in-flight Copilot stages, corrupting a running binary on disk, or poisoning cached release artifacts with dirty working-tree builds (PRs `#85`, `#86`, `#131`, `#134`).
3. **Machine-parseable supervisor semantics:** External supervisors (`tools/run-agent`, systemd, container orchestrators) must distinguish clean shutdown (`0`), transient/fatal errors (`1`), restart-for-update (`75`), and non-retryable duplicate-instance conflicts (`78`).
4. **Uniform Git credential hygiene:** [ADR 0006](./0006-github-app-agent-identities.md) originally scoped `GIT_ASKPASS` injection to branch pushes, leaving remote `fetch` operations (private repositories, Stage 4 PR commit fetches, Stage 5c `origin/main` syncs) and multi-repo `--update-repo-dir` supervision without a unified token-resolution and isolation contract (resolved in PR `#131`).

This ADR retroactively codifies the implemented host-level safety contracts and settles the cross-host `(repo, agent)` singleton lease protocol so Issue `#125` can be implemented without open design ambiguity.

## Decisions

### 1. Runner startup lifecycle and same-host `(repo, agent)` advisory lock

`fabrica run` executes startup initialization in strict order so a duplicate instance never mutates local worktrees, emits conflicting fleet heartbeats, or touches GitHub state:

1. Run non-mutating preflight (`run_doctor`) to validate tools, credentials, `.fabrica/config.yml`, and resolve `(target_repo, backlog_issue, actor_login)` and `repo_root`.
2. Generate a fresh UUID v4 `run_id`.
3. **Acquire the same-host `(repo, agent)` OS advisory lock** (`crates/fabrica-runner/src/instance_lock.rs`), reading any previous `InstanceLockMetadata.run_id` from the lock file before truncating and rewriting it. On conflict, exit immediately with code `78`.
4. Wire `SIGTERM`/`SIGINT` shutdown handlers and construct the GitHub client and `GitTokenProvider`.
5. **Acquire the cross-host `(repo, agent)` singleton lease** (Section 2) when enabled. Reclaim expired or proven dead-local-holder leases immediately; for unexpired remote or unconfirmed leases, wait boundedly for release, renewal (confirming a live duplicate), or expiry. On confirmed live contention, release the same-host lock and exit with code `78`; on `SIGTERM`/`SIGINT` during wait, release the same-host lock and exit with code `0`.
6. Validate worktree placement, reap stale dead-PID Fabrica worktrees under `<workdir>/<sanitized-agent-login>/`, start telemetry/heartbeat reporting, and enter the Stage 1–7 loop.

#### Same-host lock invariants

* **Directory resolution precedence** (`resolve_lock_dir`):
  1. `FABRICA_INSTANCE_LOCK_DIR` (when set and non-empty after trimming)
  2. `$XDG_RUNTIME_DIR/fabrica/locks`
  3. `$XDG_STATE_HOME/fabrica/locks`
  4. `$HOME/.local/state/fabrica/locks`
  5. `std::env::temp_dir()/fabrica-locks`
* **Key normalization and collision-resistant filename** (`lock_file_name`):
  * Normalize `repo` via `repo.trim().to_ascii_lowercase()` and `agent` via `agent.trim().trim_start_matches('@').to_ascii_lowercase()`.
  * Sanitize each segment to lowercase ASCII alphanumerics with collapsed `-` separators, trimmed of leading/trailing `-`, bounded to 64 characters (fallback `"repo"` / `"agent"`).
  * Fold a 32-bit FNV-1a hash over `norm_repo + "\0" + norm_agent` so distinct inputs that sanitize identically (for example `org/foo-bar` vs. `org/foo_bar`) never collide:

    ```text
    {sanitized_repo}--{sanitized_agent}-{hash:08x}.lock
    ```

* **Open, lock, and metadata protocol**:
  * Open with `read(true).write(true).create(true).truncate(false)` so a contending process never wipes the active holder's metadata before `File::try_lock()` returns `TryLockError::WouldBlock`.
  * On lock acquisition, read and parse any previous `InstanceLockMetadata.run_id` from the lock file (treating empty or unparseable contents as `None`) for cross-host dead-local-holder verification (Section 2), then truncate (`set_len(0)`), seek to `0`, write pretty-printed `InstanceLockMetadata` JSON (`pid`, `run_id`, `repo`, `agent`, `repo_root`, `started_at` in UTC RFC 3339), and flush.
  * On `WouldBlock`, retry reading holder metadata up to 5 attempts with a `10ms` delay to tolerate the brief window between `try_lock()` and `write_metadata()`, then fail fast with `DUPLICATE_INSTANCE_EXIT_CODE` (`78`) and a redacted `fatal_config_error` diagnostic surfacing holder details and lock path.
* **Release and crash semantics**:
  * `InstanceLockGuard::drop` explicitly calls `self.file.unlock()` before closing the file descriptor so concurrent subprocess spawns cannot transiently keep the `flock(2)` lock alive via an inherited descriptor prior to `exec`.
  * The lock file is intentionally left on disk on drop to prevent the Unix `flock(2)` unlink-and-recreate race between concurrent starters.
  * On abrupt termination (`SIGKILL` / `OOMKill`), the OS kernel automatically releases the lock with zero manual intervention.

### 2. Cross-host `(repo, agent)` singleton lease protocol (Issue #125)

Multi-container and multi-host deployments do not share a local lock directory. To prevent accidental duplicate `(repo, agent)` runners across containers or VMs without introducing a mandatory external database dependency, Fabrica uses a **short-TTL Git-ref lease inside the target repository**, reusing the [ADR 0004](./0004-backlog-schema-parser-and-lock-protocol.md) GitHub Git Data API orphan-commit and authoritative HTTP `Date` server-clock protocol.

#### Contract boundary and future ledger pluggability

**Option A:** `fabrica-core` defines `RunnerLease` (`acquire`, `renew`, `release`). `GitHubRunnerLeaseAdapter` owns the Git SHA and returns the holder, version and server deadlines on contention. A future [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md) Phase 2 ledger can implement the same port without changing runner lifecycle or exit codes.

The defaults are a 180-second TTL and 60-second renewal interval. Require `renewal_interval < effective_ttl / 2` after clamping, never equality. Without a usable GitHub `Date` on either lookup, fail acquisition rather than substituting local time. GitHub REST has no atomic compare-and-delete: recheck the SHA immediately before stale cleanup or release and never replay an ambiguous deletion.

#### Ref path and key normalization

Because the lease ref lives in the target GitHub repository (`repos/{owner}/{repo}/git/...`), the `repo` dimension of `(repo, agent)` is inherently isolated by repository boundary:

* Normalize `agent`: `norm_agent = agent.trim().trim_start_matches('@').to_ascii_lowercase()`.
* Compute `<agent-key>` using the same segment sanitizer (lowercase ASCII alphanumerics, collapsed `-`, max 64 chars, fallback `"agent"`) and a 32-bit FNV-1a hash of `norm_agent`:

  ```text
  refs/fabrica/locks/runner/{sanitized_agent}-{hash:08x}
  ```

* The ref name MUST NOT end in `.lock` (forbidden by `git-check-ref-format`).
* Living under `refs/fabrica/locks/*` keeps runner leases out of `refs/heads/*` and `refs/tags/*`, avoids triggering CI workflows, and bypasses branch protection on `main`.
* Multi-repo single-agent concurrency (`(repoA, alejandro)` + `(repoB, alejandro)`) operates on independent repositories with zero contention; multi-agent single-repo concurrency (`(repoA, alejandro)` + `(repoA, beatriz)`) operates on distinct ref names with zero contention.

#### Canonical lease commit message schema

Each lease acquisition or renewal creates a lightweight commit via `POST /repos/{owner}/{repo}/git/commits` reusing the default branch's tree SHA (zero new blobs or trees uploaded) and omitting `author` and `committer` so GitHub stamps `committer.date` with its authoritative UTC server clock:

```text
fabrica:lease refs/fabrica/locks/runner/timfpark-agent-alejandro-bot-1a2b3c4d

schema_version: 1
lease_ref: refs/fabrica/locks/runner/timfpark-agent-alejandro-bot-1a2b3c4d
lease_id: 4f9c2a1b-7e30-4c8d-9a1e-2b3c4d5e6f7a
holder: timfpark-agent-alejandro[bot]
run_id: 8f3b2c4e-9d1a-4b7f-a2c1-5e6d7f8a9b0c
repo: timfpark/fabrica
host: runner-pod-0
pid: 4219
acquired_at: 2026-12-13T18:30:00Z
renewed_at: 2026-12-13T18:30:00Z
expires_at: 2026-12-13T18:33:00Z
ttl_seconds: 180
```

Field rules:

* Initial acquisition commits use `parents: []` (orphan commit).
* Renewal commits use `parents: [<current_my_sha>]` so GitHub's non-force `PATCH` enforces atomic compare-and-swap (see Renewal below).
* `host` is a sanitized, non-empty local hostname (capped at 64 ASCII characters, fallback `"unknown"`), used solely for operator diagnostics and contention messages (never as a PID-namespace or filesystem-identity boundary, since `--network host` containers, `hostNetwork: true` pods, fixed Compose `hostname:` services, and cloned VMs can share hostnames across isolated namespaces).

#### Configuration keys (`.fabrica/config.yml`, `version: 1`)

Additive fields under `locks:` with backward-compatible defaults:

```yaml
locks:
  runner_lease_enabled: true                # Enable cross-host (repo, agent) Git-ref singleton lease
  runner_lease_ttl_seconds: 180             # Lease TTL in seconds (clamped to [60, 900])
  runner_lease_renew_interval_seconds: 60   # Background renewal cadence (must be < ttl / 2)
```

Operators may also override `runner_lease_enabled` via `FABRICA_RUNNER_LEASE_ENABLED=false` for isolated offline/local testing.

#### Authoritative expiry, acquisition, and contention handling

Expiry uses GitHub's server clock exclusively (matching [ADR 0004](./0004-backlog-schema-parser-and-lock-protocol.md)):

```text
server_now > committer.date + effective_ttl_seconds + locks.clock_skew_grace_seconds
```

where `server_now` is taken from the HTTP `Date` response header of the `GET` inspecting the ref/commit, `committer.date` is GitHub's server timestamp on the lease commit, and `effective_ttl_seconds` is parsed from `ttl_seconds` clamped to `[60, 900]` (falling back to `locks.runner_lease_ttl_seconds` if the commit body is malformed).

Acquisition procedure (bounded by `locks.max_acquire_attempts`, default `5`, for stale-lease takeover races):

1. Create an orphan lease commit (`parents: []`) and call `POST /repos/{owner}/{repo}/git/refs` with `{"ref": "<lease_ref>", "sha": "<my_sha>"}`.
2. **HTTP `201 Created`:** Lease acquired. Emit `lock.acquired` (`lock_ref`, `lock_id: lease_id`, `scope: "runner"`) and start the background renewal task.
3. **HTTP `422 Unprocessable Entity`:** Fetch `GET /repos/{owner}/{repo}/git/ref/<lease_ref_suffix>` (capturing `server_now` and `existing_sha`) and `GET /repos/{owner}/{repo}/git/commits/{existing_sha}`.
   * If `404`, the previous holder just released the lease; retry step 1 immediately.
   * **Expired lease** (`server_now > committer.date + effective_ttl_seconds + locks.clock_skew_grace_seconds`): apply [ADR 0004](./0004-backlog-schema-parser-and-lock-protocol.md)'s race-mitigated stale-lease cleanup: sleep randomized `[100, 500] ms`, re-read `GET` ref to confirm `object.sha == S_old`, call `DELETE /repos/{owner}/{repo}/git/refs/<lease_ref_suffix>` (ignoring `404`/`422`), emit `lock.stale_deleted` (`reason: "expired"`, `scope: "runner"`), create a fresh orphan commit, and loop to step 1.
   * **Unexpired lease, dead local holder** (`previous_lock_file_run_id` read from the same-host lock file in startup step 3 equals `Some(existing.run_id)`, `existing.run_id != my_run_id`, and extra guard `existing.pid != my_pid && !pid_is_alive(existing.pid)` via `kill(existing.pid, 0)`): matching `existing.run_id == previous_lock_file_run_id` proves the lease holder previously owned this exact same-host `flock`, which this process now holds exclusively (and because `InstanceLockGuard` is held for the runner's full lifetime and dropped only after stopping lease renewal and attempting release, that prior holder is dead or exiting). Tying immediate reclaim to the same-host lock file rather than hostname prevents false-positive reclaims when isolated containers or VMs share a hostname (`--network host`, `hostNetwork: true`, fixed Compose `hostname:`, cloned VMs). Treat the lease as stale (for example, after a local `SIGKILL`/`OOMKill`), emit `lock.stale_deleted` (`reason: "dead_local_holder"`, `scope: "runner"`), and reclaim it immediately through the same race-mitigated `DELETE` path above before looping to step 1.
   * **Unexpired lease, remote or unconfirmed holder** (`previous_lock_file_run_id` is `None` or does not match `existing.run_id`, or `existing.pid` is alive or equals `my_pid` as in containerized PID 1): record `initial_sha = existing_sha` and enter a **signal-interruptible bounded liveness wait** up to the lease's remaining TTL (`committer.date + effective_ttl_seconds + locks.clock_skew_grace_seconds`), polling `GET` ref every `min(runner_lease_renew_interval_seconds / 2, 15s)` with jitter (capped to remaining TTL):
     * If `SIGTERM`/`SIGINT` arrives while waiting, drop the same-host lock and exit cleanly with code `0`.
     * If `GET` returns `404` (previous holder released cleanly, such as during a rolling restart), retry step 1 immediately.
     * If `object.sha != initial_sha` (the remote holder pushed a renewal commit, proving it is **live**), **fail fast immediately**: emit `lock.contention` (`lock_ref`, `holder`, `expired: false`, `confirmed_live: true`, `scope: "runner"`), print a redacted `fatal_config_error` surfacing the active holder's `run_id`, `host`, `pid`, `expires_at`, and `lease_ref`, drop the same-host lock, and exit with **code `78`** (`DUPLICATE_INSTANCE_EXIT_CODE`). Because config validation enforces `runner_lease_renew_interval_seconds < runner_lease_ttl_seconds / 2`, a live remote holder is guaranteed to renew and be detected before expiry.
     * If `server_now > committer.date + effective_ttl_seconds + locks.clock_skew_grace_seconds` while `object.sha == initial_sha` (the remote holder died via `SIGKILL`/`OOMKill`/node loss without renewing), reclaim via the race-mitigated stale-lease `DELETE` path (`reason: "expired"`) and loop to step 1 without exiting `78` or triggering container crash loops.
4. **HTTP `429` / `5xx` / transient network error:** Apply bounded retry backoff; if still unreachable at startup, fail with exit code `1`.

#### Background renewal during long stages (atomic fast-forward CAS)

Because individual Copilot stages (such as `implementation` with a 30-minute timeout) and `checks.local_command` runs block the main stage loop, lease renewal runs in an independent Tokio background task spawned immediately after acquisition:

1. Every `locks.runner_lease_renew_interval_seconds` (default `60s`), create a renewal commit with `parents: [<current_my_sha>]`, preserving `lease_id`, `run_id`, and `acquired_at` while updating `renewed_at` and `expires_at`.
2. Call `PATCH /repos/{owner}/{repo}/git/refs/<lease_ref_suffix>` with `{"sha": "<new_sha>", "force": false}`.
   * **HTTP `200 OK`:** Advance `current_my_sha = new_sha` and `current_committer_date = new_commit.committer.date`. Because `force: false` requires `<current_my_sha>` to be an ancestor of `<new_sha>`, GitHub enforces an **atomic server-side compare-and-swap** with zero TOCTOU window: if another runner replaced the ref with an unrelated orphan commit, `PATCH` is rejected atomically.
   * **HTTP `429` / `5xx` / transient network error:** Retry with exponential backoff while `server_now < current_committer_date + ttl_seconds - locks.min_remaining_ttl_seconds`.
   * **HTTP `422` (non-fast-forward), `404` (ref deleted), or TTL margin exhausted:** Emit `lock.ownership_lost` (`phase: "renew"`, `lock_ref`, `scope: "runner"`) and immediately trigger graceful shutdown via the runner's shared `shutdown_tx` watch channel so a partitioned runner stops mutating GitHub state rather than continuing split-brain work. On lease loss, `fabrica run` exits non-zero (`1`, or `78` if a distinct live `run_id` is confirmed to hold the ref).

#### Graceful release and crash recovery

* **Best-effort release on every non-`SIGKILL` exit path:** `fabrica run` releases the cross-host lease on *every* exit path that runs user code—including `SIGTERM`/`SIGINT` (`0`), `--once` (`0`), `--exit-on-main-update` (`75`), unrecoverable runtime errors (`1`), and unwinding panics (via a cleanup/drop guard executed before dropping `InstanceLockGuard`). After in-flight worktree cleanup completes and `runner.stopped` is flushed, the runner cancels and awaits the renewal task, verifies `GET` ref `object.sha == <current_my_sha>` (naturally skipping deletion after `lock.ownership_lost`), calls `DELETE /repos/{owner}/{repo}/git/refs/<lease_ref_suffix>` (ignoring `404`/`422`), and emits `lock.released` (`verified: true/false`, `hold_ms`, `scope: "runner"`). Releasing before dropping `InstanceLockGuard` allows immediate supervised restarts (`tools/run-agent` on exit `75` or `1`) to reacquire both locks without waiting for TTL expiry.
* **Abrupt termination (`SIGKILL` / `OOMKill` / node loss):** Renewal stops immediately.
  * **Same-host restart** (`tools/run-agent`, `systemd`): the OS kernel releases the same-host `flock` immediately, and the restarted runner reads the prior `run_id` from the lock file before rewriting it, confirms `existing.run_id == previous_lock_file_run_id` (plus `existing.pid != my_pid && !pid_is_alive(existing.pid)`), and reclaims the stale Git-ref lease immediately without waiting for TTL expiry or exiting `78`.
  * **Cross-host or container-PID-1 restart** (Kubernetes, Docker Compose, ACA, ECS): the replacement runner waits boundedly for the lease's remaining TTL (~185s upper bound at defaults), confirms `object.sha` does not advance, and reclaims the expired lease cleanly on first startup without exiting `78` or entering crash-loop backoff.

### 3. Canonical `fabrica run` exit-code contract and phase-boundary self-updating

`fabrica run` exposes a stable four-code exit contract (mirrored in [docs/cli.md](../cli.md)) using BSD `sysexits.h` values for supervisor-actionable exits:

| Exit code | Rust constant                  | Condition                                                                                                       | Expected supervisor behavior                                 |
|-----------|--------------------------------|-----------------------------------------------------------------------------------------------------------------|--------------------------------------------------------------|
| `0`       | `ExitCode::SUCCESS`            | Clean `--once` completion, subcommand success, or graceful `SIGTERM`/`SIGINT` shutdown                          | Stop cleanly; do not restart                                 |
| `1`       | `ExitCode::FAILURE`            | Preflight failure, invalid CLI/config, unrecoverable runtime error, or lost cross-host runner lease             | Apply retry backoff (`--retry-delay` or orchestrator policy) |
| `75`      | `UPDATE_AVAILABLE_EXIT_CODE`   | `--exit-on-main-update`: tracked update branch advanced ahead of baseline SHA at a safe boundary                | Pull update repo, stage/rebuild binary, restart immediately  |
| `78`      | `DUPLICATE_INSTANCE_EXIT_CODE` | Same-host advisory lock is held locally, or cross-host singleton lease is confirmed held by another live runner | **Fail fast without retry** (prevent spin-retry loops)       |

`fabrica run` and `fabrica doctor` exit `1` when a required configuration, capability, or governance check fails. Fail-fast means the current invocation stops before processing work. `tools/run-agent` retries after its configured delay, so correcting permissions or repository settings can restore service without restarting the supervisor. Only a confirmed duplicate instance warrants exit `78`.

#### Phase-boundary update detection (`--exit-on-main-update`)

* `--exit-on-main-update` conflicts with `--once`. Two hidden companion flags (`--update-baseline-sha <sha>` and `--update-repo-dir <path>`, both requiring `--exit-on-main-update`) allow external supervisors to pass the exact commit SHA built into the running binary and point update polling at a Fabrica source checkout distinct from the target repository.
* If `--update-baseline-sha` is omitted, `IssueAgentRunner::run_until_main_update` captures the initial `fetch_origin_main_sha()` at startup as `tracked_baseline`.
* Update checks run **strictly at safe phase/idle boundaries**—after `run_once()` returns from a completed Stage 1–7 action or idle poll, never mid-stage, never while holding `refs/fabrica/locks/backlog`, and never while an active worktree lease is open.
* When the freshly fetched remote SHA diverges from `tracked_baseline` (using prefix-aware `shas_match`), the runner transitions heartbeat state to `RunnerState::Draining`, returns `CycleOutcome::UpdateAvailable`, emits `runner.stopped`, flushes telemetry, releases leases and locks, and exits with code `75`.
* When `--update-repo-dir` resolves to a different canonical path than the target `repo_root`, `fabrica-runner` resolves the update checkout's own default branch (`resolve_local_default_branch(update_dir)`) independently of the target repository's `default_branch`.

#### Local supervision invariants (`tools/run-agent`)

`tools/run-agent` provides development-time self-updating supervision for one or more concurrent local agents sharing a single Fabrica checkout:

* **Serialized fetch/build lock:** Acquires an atomic `mkdir` directory lock at `<git-common-dir>/fabrica-run-agent-update.lock` storing the holder `pid`, reaping stale locks when `kill -0 <pid>` fails. Multiple local agents exiting `75` simultaneously serialize cleanly so only the first builds while peers reuse the cached binary for the same commit.
* **Isolated builds ([ADR 0033](./0033-isolated-supervisor-builds.md)):** Automatic runs use a detached worktree at the fetched commit and a separate cache. Only `--no-pull` builds local `HEAD` and any working changes.
* **Immutable per-SHA release binary cache:** Builds with `FABRICA_GIT_SHA=<short_sha>` and stages clean builds atomically (`cp` -> `chmod 0755` -> `mv -f`) into `<target_dir>/fabrica-agent-bins/fabrica-<short_sha>`, verifying `fabrica version` reports `(<short_sha>,` before caching and pruning older cached binaries beyond `MAX_CACHED_BINS=5`. Running agents execute immutable binaries and are never overwritten in place.
* **Dirty-tree cache-poisoning prevention:** When `git status --porcelain` is non-empty, `tools/run-agent` never writes to `fabrica-<short_sha>`; it stages a private per-PID binary (`fabrica-<short_sha>-dirty-<pid>`) and removes it on `EXIT`.
* **Signal and exit-code discipline:** Traps `INT`/`TERM`, forwards the signal to `CHILD_PID`, re-waits if `wait` is interrupted by the trap, restarts immediately on `75`, exits immediately without retry on `0` or `78`, and sleeps `--retry-delay` (default `10s`) on other non-zero exits (such as `1` or signal death like `137`). Because `fabrica run` releases its cross-host lease on all non-`SIGKILL` exits and reclaims proven dead-local-holder leases immediately on restart after `SIGKILL`/`OOMKill`, supervised retries recover cleanly while `78` remains strictly reserved for confirmed live duplicate instances.

### 4. Generalized credential-safe remote Git execution (`crates/fabrica-git`)

All remote Git operations (`fetch` and `push`, including `origin/<default_branch>` refresh, Stage 4 PR commit fetch, Stage 5c merge/ancestry checks, and feature-branch push) execute through a unified credential-safe helper (`scrubbed_git_command` + `run_git_with_token_raw`) in `crates/fabrica-git`:

* **Non-interactive and scrubbed environment:** Every Git invocation sets `GIT_TERMINAL_PROMPT=0` and strips `COPILOT_GITHUB_TOKEN` and all `COPILOT_PROVIDER_*` environment variables so Copilot credentials can never leak into Git subprocesses or local hooks.
* **Ephemeral `GIT_ASKPASS` with credential-helper suppression:** When a `SecretString` token is supplied, `fabrica-git` creates a mode-`0700` `tempfile::TempDir` containing a mode-`0700` `askpass.sh` that returns `x-access-token` for username prompts and `$FABRICA_GIT_AUTH_TOKEN` for password prompts, disables host credential helpers via `GIT_CONFIG_COUNT=1` / `credential.helper=""`, registers the token with `SecretRedactor` to scrub `stderr` on error, and deletes the directory via RAII on return.
* **Dynamic per-operation token resolution:** `fabrica-runner` injects a synchronous `GitTokenProvider` (`crates/fabrica-runner/src/git_auth.rs`) wrapping `AgentAppTokenProvider::current_token()` (auto-refreshing five minutes before one-hour installation-token expiry per [ADR 0006](./0006-github-app-agent-identities.md)) or static `GH_TOKEN`. Resolving the token freshly before each remote Git call prevents long-running runners from failing with expired installation tokens.
* **Update-repository credential isolation:** In `GitWorkspaceAdapter::fetch_origin_main_sha`, when `update_repo_root` is configured and `!paths_equivalent(update_dir, &repo_root)`, `fabrica-git` explicitly passes `token = None` so a target repository's installation token is never sent to a separate update repository's remote.

## Alternatives considered

### Relying solely on the same-host advisory lock for multi-container pools

Rejected. Container orchestrators (Docker Compose, Kubernetes, Azure Container Apps, ECS) give each replica an isolated local filesystem. A misconfigured replica count or overlapping rolling restart would launch two containers with the same `(repo, agent)` identity undetected, causing race conditions on Backlog claims, review claims, and telemetry fleet state.

### Requiring the ADR 0007 Phase 2 central telemetry ledger for cross-host leases

Rejected as the primary mechanism. `fabrica-telemetry-api` is optional per [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md) (stateless pools are a first-class deployment mode), and Phase 2 ledger storage is not yet implemented. Using a Git-ref lease in the target repository requires zero additional infrastructure while exposing `RunnerLease` so a Phase 2 ledger backend can be plugged in later if desired.

### Using `PATCH` with `force: true` or `git push --force` for cross-host lease renewal

Rejected. `force: true` overwrites the ref unconditionally, creating a TOCTOU race where a stalled runner could overwrite a replacement runner's newly acquired lease. Creating renewal commits with `parents: [<current_my_sha>]` and calling `PATCH` with `force: false` gives true server-enforced atomic compare-and-swap via GitHub's fast-forward check.

### Storing same-host locks inside `<git-common-dir>` or unlinking lock files on drop

Rejected. Two separate local clones of the same target repository on one developer workstation have different `<git-common-dir>` paths and would fail to detect duplicate `(repo, agent)` runners. Unlinking an `flock(2)` file on drop introduces the classic Unix inode race where process B locks the unlinked inode while process C creates and locks a new file at the same path.

### Using exit code `1` for duplicate instances and available updates

Rejected. Collapsing duplicate-instance conflicts and planned update restarts into generic exit code `1` forces supervisors to scrape `stderr` text or spin-retry duplicate instances indefinitely. Dedicated `sysexits.h` codes (`75` and `78`) keep supervision deterministic and shell-friendly.

### Rebuilding `target/release/fabrica` in place or sharing target-repo tokens with `--update-repo-dir`

Rejected. Overwriting a live binary in place while sibling local agents are executing causes `ETXTBSY` failures or inconsistent behavior across restarts, and forwarding a target repository's installation token to a distinct `--update-repo-dir` remote violates least-privilege repository scoping.

## Consequences

### Positive

* **Defense-in-depth singleton safety:** Duplicate `(repo, agent)` runners fail fast locally with zero network calls (same-host `flock`) and across containers/VMs (cross-host Git-ref lease), surfacing actionable holder metadata and exit code `78`.
* **Zero-infrastructure cross-host coordination:** Multi-container pools gain distributed singleton protection and automatic crash recovery (~185s upper bound at defaults) using existing repository `contents: write` permissions and authoritative GitHub server time.
* **Safe unattended local supervision:** Multi-agent local checkouts self-update cleanly at phase boundaries without interrupting in-flight work, corrupting running binaries, or poisoning binary caches from dirty trees.
* **Consistent credential hygiene:** Every remote Git `fetch` and `push` benefits from auto-refreshing GitHub App tokens, `COPILOT_*` scrubbing, stderr redaction, and strict target-vs-update repository token isolation.

### Trade-offs and follow-up work

* **GitHub API overhead for cross-host renewal:** One runner consumes two lightweight Git Data API calls per minute (`POST /git/commits` + `PATCH /git/refs`), or ~120 requests/hour out of GitHub's 5,000 requests/hour per-installation quota (2.4%). Increasing `locks.runner_lease_renew_interval_seconds` reduces API usage proportionally at the cost of a longer crash-recovery TTL.
* **Implementation tracked in Issue #125:** #446 supplies `RunnerLease` and the Git-ref adapter. #447 wires them into `fabrica run`, including configuration, interval validation, liveness waits, background renewal, shutdown and duplicate-instance exits. The adapter alone does not enable cross-host protection.
