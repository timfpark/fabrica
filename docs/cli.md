---
title: Fabrica CLI Reference
description: Canonical reference for the fabrica CLI subcommands, configuration precedence, environment overrides, and exit codes
author: Tim Park
ms.date: 2026-12-19
ms.topic: reference
keywords:
  - cli
  - fabrica
  - subcommands
  - environment variables
  - exit codes
  - pool
estimated_reading_time: 6
---

## Overview

`fabrica` (built from `crates/fabrica-runner`) is the deterministic outer Issue Agent runner and pool management CLI. When working directly from a local source checkout without installing `fabrica` globally, substitute `./tools/cli` for `fabrica` (see [tools/README.md](../tools/README.md)).

For end-to-end deployment, identity setup, and multi-agent pool operations, see the [Operations and Multi-Agent Pool Runbook](./operations.md).

## Configuration precedence

Runtime settings resolve strictly in the following order (highest to lowest):

1. **CLI flags** (for example `--repo`, `--model`, `--max-credits-per-issue`, `--log-format`)
2. **Environment variables** (`FABRICA_*`)
3. **`.fabrica/config.yml`** read from `origin/<default>` (or the explicit `--config <path>` file)
4. **Built-in defaults**

Stage-specific model, reasoning-effort, and context-tier settings follow the per-stage precedence chain from [ADR 0003](./adrs/0003-stage-prompts-contracts-observability.md):

* `CLI --model` > `FABRICA_MODEL_<STAGE>` > `FABRICA_MODEL` > `models.<stage>` > `models.default`
* `CLI --reasoning-effort` > `FABRICA_REASONING_EFFORT_<STAGE>` > `FABRICA_REASONING_EFFORT` > `reasoning_effort.<stage>` > `reasoning_effort.default`
* `CLI --context-tier` > `FABRICA_CONTEXT_TIER_<STAGE>` > `FABRICA_CONTEXT_TIER` > `context_tier.<stage>` > `context_tier.default`

Delivery `<STAGE>` suffixes are `READINESS`, `IMPLEMENTATION`, `REVIEW`, `FEEDBACK`, `CI_FIX`, `CONFLICT_RESOLUTION`, and `FOLLOWUP`. Model and reasoning-effort overrides also accept `DECOMPOSITION` and `DECOMPOSITION_CRITIQUE`.

The built-in and generated configurations set `models.default` to `gpt-6.3-astra`. Only Stage 4 code review has a separate default (`models.review: gemini-4-neon`). Changing `models.default` affects every unpinned stage, including implementation. Set `models.review: null` to make review inherit it too.

The optional [ADR 0011 decomposition settings](./adrs/0011-automated-issue-decomposition.md#4-guardrails-configuration-and-observability) default to `mode: off`. Drafting inherits `models.default`; independent critique inherits the effective `models.review`. In `manual` or `auto`, the proposing agent creates children only after [human approval](./operations.md#approve-a-proposed-split).

### Backlog conflict policy

Omit `backlog.conflict_policy` or set it to `off` (the default) to keep human priority among eligible issues, with no extra scheduling reads or writes. No onboarding, permissions or labels are required.

The only other value, `prefer`, configures [subsystem-aware selection](./adrs/0035-subsystem-aware-backlog-selection.md) for the central Backlog Issue. It requires `backlog.max_deferral_age_seconds` as a positive whole number of seconds. There is no default limit. Stay `off` until you have a [measured baseline and human approval](./scheduling-trial.md). Only trusted YAML from `origin/<default>` or an explicit `--config` file can opt in, not an implicit worktree fallback.

Run `fabrica doctor --json` and check `config_source` and the `backlog_conflict_policy` result. Expect `off` unless you opted in. For `prefer`, the check reports the validated limit or warns that `project_v2` falls back to `off`. This fallback does not bypass the separate backend availability check.

Only Stage 1 Tier 3 uses `prefer`. Among the first five live-eligible issues, it chooses the one sharing subsystems with the fewest owned backlog issues. Human priority breaks ties and applies when ownership or tag evidence is incomplete. PR-only work counts toward the repository cap, not the score. Selection never moves rows or changes prerequisites.

The age check for `prefer` measures GitHub server time since the latest verified removal of `needs-triage`, not issue creation or poll count. Restarts, skips and reordering never reset age. Only issues a tentative winner would bypass need a lookup (at most four, outside the lease). If any has reached the limit or has a missing, uncertain or future timestamp, keep the first eligible issue. Incomplete history, timeout or rate pressure cancels the preference. A changed candidate window invalidates the evidence; each write, including a verification retry, requires a fresh server-time check.

A preference is not a reservation. The runner rechecks the policy, eligible window, ownership, tags and both capacity limits under the backlog lease. A lost claim returns to Tier 1 without another preference that poll. Users undo only their tentative assignment on a confirmed loss. Apps never self-assign. An uncertain write requires a live readback before rollback or dispatch to Stage 2.

### Trusted agent logins

For a multi-agent `GH_TOKEN` pool, list **all automated agents, never human reviewers**, on every runner. For example, set `trusted_logins: [agent-alpha, agent-beta]` under `agents` as shown in the [pool setup example](./operations.md#configure-a-machine-user-pool). A single non-bot agent can leave the list empty.

Repeated `--trusted-agent-login` flags > comma-separated `FABRICA_TRUSTED_AGENT_LOGINS` > `agents.trusted_logins` > `[]`. Each source replaces the entire lower-priority list. Only `origin/<default>` or an explicit operator `--config` file supplies trusted YAML, not an implicit worktree fallback. Logins are case-insensitive. The runner implicitly trusts itself, but substitute re-review requires both reviewers to be explicitly listed.

* **Markers and reviews:** The roster establishes cross-agent [Tier 1 marker](./adrs/0016-github-marker-protocol-and-trust-boundary-security-model.md) trust, subject to scope checks. Verified `write`, `maintain` or `admin` access can satisfy general Tier 1 checks for a non-bot GitHub `User`, but never establishes pool membership. Fabrica routes blocking `CHANGES_REQUESTED` reviews from `[bot]` accounts and pool members to automated re-review. An unlisted machine user can be mistaken for a human.
* **Human-only actions:** The runner and pool peers cannot be human owners or requested human reviewers, provide Stage 6a human approval, issue Tier 2 human commands or reset the retry window by removing `needs-human`.
* **Suggestions:** Only an explicitly listed peer other than the runner and PR author can supply a verified `fabrica:suggestion` eligible for Stage 5a auto-application. Human suggestions remain hints.

### Required workflow edits

`agents.workflow_edit_issues` is a list of positive issue numbers in the target repository (default `[]`). Only `origin/<default>` or an explicit operator `--config` file can supply it. For example, `workflow_edit_issues: [217, 250]` under `agents` requires [verified workflow push access](./operations.md#publishing-workflow-edits) after readiness for those two issues. It grants no permissions and has no effect on merge policy.

### External CI before review

With `review.wait_for_ci: true` (default), Draft promotion and peer review require external evidence on the exact PR head. Omitting `reconciliation.ci` requires at least one external result, all external names in the reviewed `# Fabrica required CI contexts:` onboarding note and all contexts already seen on this head by the runner. It cannot detect a job that has never appeared and was not declared. To cover staggered jobs, list every expected context in the trusted version 1 configuration:

```yaml
reconciliation:
  ci:
    - { kind: check_run, name: Build }
    - { kind: commit_status, name: integration }
```

The list is a minimum, not an allowlist. Names are trimmed and compared case-insensitively within each kind. Empty lists, blank or duplicate keys, `fabrica/` Check Runs, omissions of known external requirements and Commit Status requirements with `checks.include_commit_statuses: false` are invalid. Only Check Runs with the `fabrica/` prefix are excluded, not similarly named statuses.

Set `reconciliation.ci: none` only for a repository deliberately without external CI. Complete empty reads permit review as **not required**, not passed. Unexpected external results block review. After approval, `ci_not_required` requests manual merge. Separately, `review.wait_for_ci: false` allows opening Ready and reviewing without waiting for CI. `review.draft_pr_lifecycle: false` disables Draft transitions only. Neither setting waives Stage 6's nonempty, nonshrinking passing evidence or approvals.

See [verification and recovery](./operations.md#verify-external-ci-before-review) before upgrading.

### Merge delivery, commit strategy and branch updates

Existing installations need no config change or new GitHub feature. These version 1 defaults are independent:

```yaml
version: 1
merge:
  mode: direct
  strategy: squash
  update_branch: local
```

* `mode` selects who completes the merge. `direct` means the runner requests an immediate merge. `auto_merge` delegates the wait to GitHub and `merge_queue` requests queue admission.
* `strategy` selects the commit history: `squash`, `merge` or `rebase`. It does not select a delivery mode.
* `update_branch` controls how Stage 5c refreshes a PR that needs a base update. `local` uses the runner's worktree. `server_first` identifies candidates for GitHub updates under [ADR 0023](./adrs/0023-native-merge-and-branch-updates.md#2-stage-5c-update-only-when-necessary).

For example, `merge: {strategy: rebase}` changes only the commit history. When editing an existing `merge` block, keep `delete_branch` and `require_human_paths` intact.

**This runner supports only `direct` and `local`.** It recognizes `auto_merge`, `merge_queue` and `server_first`, but `doctor` and `run` reject those opt-ins with exit `1` rather than substituting defaults. GitHub settings never opt you in. Check the `merge_policy` result with `fabrica doctor --refresh-remote` or preview an explicit file with `fabrica doctor --offline --config <path>`. The runner rechecks policy before each work cycle after refreshing `origin/<default>`; `--config` pins the startup configuration instead.

Disabling a mode does not disable [pending PR recovery](./operations.md#pending-pr-index). Tier 1 observes existing requests before resuming owned work and may withdraw a verified author request. It never submits a replacement.

Online `delivery_capabilities` checks the actual default branch, allowed merge methods, effective rules, GitHub API support and the current identity's grants. It runs alongside `rulesets_audit` without changing repository settings. A required queue blocks direct and auto-merge. Missing or incompatible evidence fails startup with exit `1`. Even with pinned configuration, the runner reads fresh evidence before discovery and again before merging. A changed target, changed capabilities or an unverified head stops dispatch, never an administrator override or fallback. See [operator verification](./operations.md#verify-delivery-capabilities).

Stage 5c compares the current head with the resolved default-branch tip before creating a sync checkout. The author repairs known conflicts and required updates before requesting review, including after feedback or CI fixes. A clean PR does not need an update just because the target advanced. Early repairs and post-review updates share the same `limits.max_sync_attempts` budget across restarts. The runner verifies the merged tip and runs `checks.local_command` before pushing. A failed gate blocks publication; `null` reports a skip. Each published head needs fresh CI and approvals.

The server-first policy excludes conflicts, incomplete mergeability, required local-check evidence and any configured pre-push verification. This repository's `./tools/check` keeps updates local.

### Advisory Rust regression verification

[Test validity](./adrs/0010-deterministic-test-validity-and-suite-integrity.md) defaults to `off`. For a pilot, install `cargo-nextest` 0.9.100 or newer on author hosts, keep the normal local gate, and configure **one** Cargo integration test target. Use the package name and repository-relative path to its conventional `tests/<target>.rs` file:

```yaml
checks:
  test_validity:
    mode: advisory
    timeout_seconds: 300
    flake_reruns: 1
    suites:
      - id: rust-nextest
        package: sample
        test_path: crates/sample/tests/regression.rs
```

Check the file with `fabrica doctor --offline --config <path>` before deploying it. Startup rejects `enforce`, other suites, arbitrary commands and unknown verifier settings. No GitHub provisioning or Check Run is involved.

The `bug` issue label, `change_class: bug_fix` from readiness or the writer, or a regression declaration triggers verification. Other changes are marked skipped. The author stage must return actual nextest IDs, not just `tests_run`:

```json
{
  "regression_tests": [
    {"suite": "rust-nextest", "test_id": "sample::regression/parser::empty_input", "kind": "regression"}
  ],
  "intentional_test_removals": []
}
```

Repeat declarations for the full branch on later pushes. A deliberate removal needs `suite`, `test_id` and a nonempty `reason` for peer review. Missing declarations, including on model-free repairs, cannot reuse earlier proof. Stage 3 and local Stage 5 pushes refresh **Validation** after local checks. Warnings neither block publication nor spend fix attempts. Stage 4 still reviews the assertions independently and never runs the verifier.

The runner compares nextest listings and executed IDs in separate detached checkouts of `git merge-base origin/<default> <head>` and the proposed commit. A new or deleted target file has an empty inventory on the side where it is absent. A third checkout restores only the committed test file onto the base. Every declared test must show a Rust assertion panic there and pass on the proposed head and all extra runs (`flake_reruns`: 0–5). The entire binary runs each time, with nextest retries disabled. Removals, new ignores, skip markers and executed-count drops are reported separately.

This pilot requires locked Cargo builds and ordinary Rust test names. Inline tests, doctests, custom harnesses, multi-file overlays and other targets are outside its scope. Custom panic messages, setup failures, incomplete reports, zero matches, timeouts (per command), and incompatible base builds are not proof. A red-to-green result distinguishes revisions, not the quality of the assertion.

Before expanding the pilot, compare similar bug fixes on the same hosts with verification off and advisory. Compare median and p95 time from implementation to push, and use `test_validity.completed` (`duration_ms`, `reason`, `verdict`, base and head counts) to isolate the extra wall time per push. Review `test_validity.integrity_violation` and warning examples with peers, separating real gaps from build failures and false alarms. Commands tagged `source: test_validity` do not enter normal execution baselines. Return to `mode: off` to stop collecting evidence.

## Shared override flags

The `run`, `doctor`, and `render-prompt` subcommands accept the following shared flags:

| Flag                            | Description                                                                                                                         |
|---------------------------------|-------------------------------------------------------------------------------------------------------------------------------------|
| `--repo <owner>/<name>`         | Target GitHub repository (overrides `FABRICA_REPO` and `.fabrica/config.yml`)                                                       |
| `--config <path>`               | Explicit `.fabrica/config.yml` path (bypasses `origin/main` lookup)                                                                 |
| `--model <model>`               | Override Copilot model for all stages (highest precedence)                                                                          |
| `--reasoning-effort <level>`    | Override reasoning effort for all stages (`none\|minimal\|low\|medium\|high\|xhigh\|max`)                                           |
| `--context-tier <tier>`         | Override context window tier for all stages (`default\|long_context`)                                                               |
| `--max-ai-credits <n>`          | Override per-session Copilot credit ceiling (`--max-ai-credits`)                                                                    |
| `--max-credits-per-issue <n>`   | Override cumulative per-issue Copilot credit ceiling                                                                                |
| `--log-format <json\|pretty>`   | Override structured log output format on `stderr` (default: `json`)                                                                 |
| `--trusted-agent-login <login>` | Repeat for each [automated pool login](#trusted-agent-logins). Replaces `FABRICA_TRUSTED_AGENT_LOGINS` and `agents.trusted_logins`. |

Planning overrides use the same precedence:

| Flag                                   | Environment variable                     | Configuration key                                         |
|----------------------------------------|------------------------------------------|-----------------------------------------------------------|
| `--decomposition-mode <mode>`          | `FABRICA_DECOMPOSITION_MODE`             | `decomposition.mode` (`off`, `manual`, `auto`)            |
| `--decomposition-seconds <n>`          | `FABRICA_DECOMPOSITION_SECONDS`          | `timeouts.decomposition_seconds` (default `600`)          |
| `--decomposition-critique-seconds <n>` | `FABRICA_DECOMPOSITION_CRITIQUE_SECONDS` | `timeouts.decomposition_critique_seconds` (default `300`) |
| `--decomposition-max-credits <n>`      | `FABRICA_DECOMPOSITION_MAX_CREDITS`      | `decomposition.max_credits` (default `null`)              |

## Subcommands

### `fabrica run`

After preflight, `fabrica run` acquires a same-host advisory lock and a cross-host GitHub lease for `(repo, agent)` before reaping stale worktrees or starting the Stages 1–7 loop. A local duplicate or a confirmed live remote holder exits `78`. An unchanged remote lease can expire during startup, allowing automatic [crash recovery](./operations.md#5-multi-agent-container-deployment-and-egress-sandboxing).

`locks.runner_lease_enabled` defaults to `true`. At startup, `locks.runner_lease_ttl_seconds` defaults to `180` and is clamped to 60–900 seconds. `locks.runner_lease_renew_interval_seconds` defaults to `60` and must be positive, strictly below half the effective TTL, and leave more than `locks.min_remaining_ttl_seconds` before expiry. Restart to apply changes. Losing the lease stops work and exits `1`. `SIGTERM` and `SIGINT` cancel work and release the lease after cleanup.

To prioritize a decision in stage prompts, cite it as `ADR 0003` or link its indexed file in the issue. The runner resolves citations against accepted entries on `origin/<default>` even without matching subsystem tags. The index and complete decision summaries share `prompts.budgets.adrs_bytes` (default `32768`); a summary that does not fit is skipped so smaller ones can still appear. See [ADR 0003](./adrs/0003-stage-prompts-contracts-observability.md#context-injection-budgets-and-deterministic-truncation) for ordering and omission reporting.

```bash
# Execute a single Stage 1-7 poll/execution cycle and exit
fabrica run --once --log-format pretty

# Run continuously (polls on polling.interval_seconds; stops cleanly on SIGTERM/SIGINT)
fabrica run --log-format pretty
```

| Flag                      | Description                                                                                                                                                     |
|---------------------------|-----------------------------------------------------------------------------------------------------------------------------------------------------------------|
| `--workdir <path>`        | Base directory for ephemeral Git worktrees (must sit outside repo root and trusted folders)                                                                     |
| `--once`                  | Execute a single poll/execution cycle and exit                                                                                                                  |
| `--wakeup-url <origin>`   | Subscribe to idle and CI wakeups at an operator-supplied private HTTPS origin. Ignored with `--once`                                                            |
| `--exit-on-main-update`   | Check `origin/main` at safe phase/idle boundaries and exit with code `75` on advance (conflicts `--once`)                                                       |
| *(shared override flags)* | `--repo`, `--config`, `--model`, `--reasoning-effort`, `--context-tier`, `--max-ai-credits`, `--max-credits-per-issue`, `--log-format`, `--trusted-agent-login` |

#### Idle discovery wakeups

Polling is the default. To opt in, inject `FABRICA_TELEMETRY_READ_TOKEN` through the runner's secret environment and run `fabrica run --wakeup-url https://telemetry.example.org`. Use a bare HTTPS origin, optionally with a port, without credentials, paths, queries or fragments. The runner never takes this destination from repository settings or `FABRICA_TELEMETRY_API_URL`. Use a dedicated telemetry read bearer, not an ingest or GitHub token. It grants API-wide read access and is redacted and removed from stage and local check environments.

The outbound [private stream](./operations.md#private-repository-wakeups) needs no inbound runner port. While idle, a live `discovery` or `ci` hint for this repository or a stream refresh can trigger one staggered extra Stage 1 poll per `polling.interval_seconds` (default `60`). Even a failed attempt spends that allowance without postponing the scheduled poll. The runner rereads GitHub and applies normal selection and claim checks. An unavailable, incompatible or unauthorized server leaves ordinary polling active. Omit the flag to disable the subscription; no token is then required.

#### Watched-head CI wakeups

The same subscription can wake Stage 5b before its next PR poll. Only a `ci` hint with the exact repository and watched `head_sha` qualifies. If `pr` is present it must also match. The runner rereads the live PR, then polls GitHub Check Runs and enabled Commit Statuses for that head. A push restarts convergence on the replacement head. A hint cannot pass CI, request a rerun or grant approval.

Hints and stream recovery share one extra read per `polling.ci_poll_interval_seconds` (default `30`), even on failure. They do not move the regular poll or restart `polling.ci_timeout_seconds` (default `1800`). Status changes without a delivery still progress on the timer. Shutdown takes precedence. Baseline, sync, lease and backoff waits are not interruptible by hints.

#### Background PR observation

`reconciliation.mode` accepts `off` (default, no extra polling), `observe` (read-only sweeps)
or `enabled` (author-owned Draft to Ready only). `enabled` requires an explicit
[external CI policy](#external-ci-before-review). Promotion requires both
`review.draft_pr_lifecycle` and `review.wait_for_ci`. `--once` never starts a worker;
foreground Tier 1c remains available and uses the same promotion safeguards in `enabled` mode.
Neither `off` nor `observe` disables foreground writes or removes the CI policy.

The default-branch mode reloads at Stage 1. A changed policy digest stops the current
sweep until reload. `--config <path>` pins **all** file settings until restart; use
it on one stopped and replaced author for a canary, not as a partial overlay.
Keep the shared policy at `observe` until the [rollout gates](./operations.md#observe-authored-prs-during-foreground-work)
pass. Never run the same identity across hosts without verified runner leases.
To roll back, restore `observe` or `off` and restart pinned runners; a shared edit
alone cannot disable them.

### `fabrica onboard`

Run `fabrica onboard` anywhere inside an existing checkout with Git and an authenticated human `gh` account. Confirm the checkout, repository, GitHub default branch and active operator with `y` or `yes`. **This first confirmation authorizes reads only.** The command requires one GitHub.com HTTPS or SSH `origin` with matching fetch and push targets. It stops on conflicting `FABRICA_REPO`, `GH_REPO`, `GH_HOST` or `repo` settings, repository redirects or missing access. It never guesses `main`.

**Upgrading an existing repository:** Run the same command with the new binary. Read the **Native GitHub preview** before approving any changes. It resolves omitted native settings from current defaults, without adding keys to opt in. `Runtime` describes what the runner attempts, not a successful GitHub operation. `Pending` means evidence is missing, not that a resource must be created. `Unavailable` identifies a known limitation. Explicit opt-outs stay in place. See the [upgrade walkthrough](./operations.md#upgrade-an-existing-repository).

For the Issue backend, `dependency_source: merged` (default) and `native` trigger a read-only GraphQL `blockedBy` probe. Unsupported hosts permit a table fallback only for `merged`; a failed read stops setup. `table` skips both the probe and backfill. Onboarding does not attach Sub-issues or provision Projects v2, merge queue, auto-merge or webhooks. Unsupported merge settings or the `project_v2` backend stop setup rather than switching modes.

The preview uses the displayed GitHub default-branch commit, not local edits. It asks for missing decisions in order: local check command, comma-separated required CI contexts (Enter for none), approval count, merge method, comma-separated reserved paths and a human `@user` or `@org/team` for missing ownership. Existing configuration, effective rules and matching pending setup can supply answers. Never enter secrets. The check command is not executed. Newly chosen CI contexts are recorded in a `# Fabrica required CI contexts:` config comment for review and verification after merge.

Review the proposed file differences, labels and Backlog Issue actions. A **separate** `y` or `yes` authorizes repository setup only. After rechecking the target, Fabrica provisions missing labels and the pinned Backlog Issue, respecting configured backlogs. It opens a PR from `fabrica/onboard` against the discovered default branch for file changes only: `.fabrica/config.yml`, missing issue forms, `AGENTS.md` guidance and scoped `.github/CODEOWNERS`. Custom rules outside the managed block retain their text. Unsupported YAML layouts, shadowed ownership files or conflicting setup work require manual reconciliation.

**Dependency backfill:** For a supported, existing Backlog Issue, onboarding previews the same links as [`fabrica backlog sync-dependencies`](#fabrica-backlog-sync-dependencies). `#11 <- #10` means issue #11 is blocked by #10. Review `WOULD_CREATE`, `ALREADY_EXISTS` and `SKIPPED` entries. If a setup PR is needed, merge it and rerun before applying links. A fresh empty table or a plan with no missing valid links needs no dependency confirmation.

Before governance checks, only a **separate** `y` or `yes` at the dependency prompt authorizes link creation, including with `--stdin`. In `merged` mode, `skip` defers backfill and continues with Markdown prerequisites intact. `no` stops onboarding. Fabrica rechecks the operator, repository, branch heads, configured Backlog, pin, body and link plan. A changed plan needs a new preview. Fabrica reads back links after writing, never removes dependencies, edits the table or changes the dependency source. Failed or unverified writes stop onboarding without rollback. Skipped entries remain unresolved and block launch in `native` mode.

Review and merge the linked PR separately, then rerun `fabrica onboard`. An open PR stops the command before governance verification. Fabrica reads the merged config and scoped `.github/CODEOWNERS` at the same GitHub default-branch commit, checks tracked paths and asks GitHub to validate owner eligibility at that commit. It checks active local and inherited rules for deletion and force-push protection, approvals, Code Owner and review requirements, merge method, linear history and the recorded CI contexts. Additional checks and stronger approval requirements are preserved. Keep `fabrica/*` checks on “Any source”.

Compatible protection needs no write. If effective controls fall short, onboarding stops before identity selection. It shows the current and required settings and identifies relevant Rulesets by source, name, ID and enforcement. For a unique active repository `fabrica-default-branch` scoped to `~DEFAULT_BRANCH`, the **Administrator change plan** lists only the gaps across all active policies. It is guidance for manual edits, not replacement JSON. Route custom, inherited, inactive, ambiguous or unreadable policy to the indicated administrator. See the [Ruleset upgrade steps](./operations.md#activate-default-branch-protection-before-upgrading-runners).

Only when there are no active rules and no conflicting Ruleset does onboarding offer the canonical JSON and ask for **separate administrator confirmation** (`y` or `yes`, `administration: write`) to create protection. Fabrica rechecks the target and plan before creation and verifies ownership and effective protection again afterward. It never replaces or deletes a Ruleset. After manual changes, rerun `fabrica onboard` and confirm the target again. Only a fresh passing audit prints `Governance verified`. Partial changes are not rolled back.

After `Governance verified`, choose `shared` (default), `repository` (the `--per-repo` pool) or `later`. Enter comma-separated names or slugs from that pool, for example `Alejandro,Beatriz,Carlos` or `Alejandro,Carlos,Fernanda`. Names must match uniquely, ignoring ASCII case. Select at least `review.required_approvals + 1` distinct write Apps. To start or extend a pool, include missing names from the displayed roster. The shared read-only context App is included automatically and never counts as a reviewer.

The identity preview compares each selected App's requested permissions with its **effective installation grants on the target repository**. For writers missing `checks: write`, `auto` skips Check Run publication and keeps PR feedback, `enforce` blocks launch and `off` skips the check. Missing `statuses: read` warns on either role unless `checks.include_commit_statuses: false`. These warnings do not by themselves block launch.

For an [existing App upgrade](./operations.md#upgrade-existing-github-app-permissions), follow the App owner and installation administrator steps in the preview. If the App already requests the grant, check for pending or declined approval instead of editing the registration again. An inconclusive probe is not a missing grant. Check GitHub access and retry. After approval, rerun `fabrica onboard` with the same pool and names. Look for `granted` on each enabled permission and check the fresh online doctor results. A current pool needs no App confirmation or changes.

**Confirm separately** for missing registrations or installations. Use a GitHub administrator account, not a Copilot login. For each new App, open the local registration link on the same machine. After redirect or at an installation link, add **only the target repository**, keeping other repositories selected. Fabrica saves each registration immediately, never replaces existing keys and never edits installation membership itself. Restore missing keys or reconcile incorrect App records and permissions rather than registering replacements.

If another writer changes the pool during registration, Fabrica preserves unrelated edits and asks you to review any changed selection. If it cannot safely save the completed App, check the pool directory for `recovery-<identity>-<id>.json` (mode `0400`). **This file contains a private key.** Never print or share it. Compare its `app` record with GitHub and `pool.json`, reconcile the intended App and its `pem` with the correct mode-`0400` key file without overwriting another identity, and remove the recovery file only after verification. Until then, onboarding and `pool provision` block that identity. Do not register the App again.

If installation is pending, finish the browser steps, rerun `fabrica onboard` and select the same pool and names. Fabrica reuses saved registrations and rechecks the authenticated bot identities and installation grants, including strict read-only access. [Configure Copilot authentication separately](./operations.md#decoupled-copilot-cli-authentication) before the final pass. Use absolute App key paths and an absolute, dedicated `COPILOT_HOME` or a separate `COPILOT_GITHUB_TOKEN`.

After selection, Fabrica rechecks merged ownership, active protections and the Backlog pin. It reads the pinned issue and checks the table with the [runner's Backlog parser](./adrs/0004-backlog-schema-parser-and-lock-protocol.md). An empty starter table or an isolated malformed row does not block launch. If the issue is unreadable or its table schema is invalid, restore access or repair the table under the [Backlog lock](#fabrica-backlog-lock). Onboarding never rewrites the issue body.

Fabrica then runs online `doctor` for each selected write App with the merged config, shared read-only App and only the other selected peers. Before launch, it prints each distinct warning on stderr with the check name, redacted detail and all affected identities. Warnings alone do not block launch. A required failure withholds **all** launch blocks but still shows warnings. Fix the reported check and rerun with the same selection.

**Launch ready** links the pinned Backlog and prints one POSIX shell block per agent. Each creates a new HTTPS clone under `$HOME`, enters it and runs `fabrica run --repo` with explicit App IDs and key paths. In token-only mode, supply `COPILOT_GITHUB_TOKEN` independently in each shell. Blocks contain no tokens or key material. They do not change the pool-wide trust list emitted by `fabrica pool env`.

Redirected input requires `--stdin`, with one answer per prompt, skipping existing decisions. Declining a confirmation, entering `cancel`, reaching EOF at a prompt, pending installation or failed verification exits `1`. Exit `0` can also mean review is pending or identities were deferred with `later`. The command never merges, starts agents or queues work. For a noninteractive report use `fabrica init --dry-run --json`.

### `fabrica init`

Idempotently provisions the [ADR 0002](./adrs/0002-issue-agent-lifecycle.md) coordination labels, the `fabrica:pending` [delivery index](./operations.md#pending-pr-index), the configured backlog, `.github/ISSUE_TEMPLATE/` forms, and a starter `.fabrica/config.yml` without overwriting existing files or labels. Provisioning `needs-decomposition` does not enable [split proposals](./operations.md#approve-a-proposed-split).

```bash
fabrica init --repo <owner>/<repo> --dry-run
fabrica init --repo <owner>/<repo>
```

| Flag                    | Description                                                                        |
|-------------------------|------------------------------------------------------------------------------------|
| `--repo <owner>/<name>` | Target GitHub repository (overrides `FABRICA_REPO` and git `origin`)               |
| `--dir <path>`          | Local directory for starter repository files (defaults to git root or current dir) |
| `--dry-run`             | Preview planned GitHub and local file actions without mutating GitHub or disk      |
| `--skip-github`         | Scaffold local starter files only; skip GitHub label and Backlog Issue creation    |
| `--json`                | Emit machine-readable JSON output                                                  |

For GitHub setup, both preview and apply read the local `.fabrica/config.yml` from the checkout selected by `--dir` or the current Git root. Its `origin` must match the target repository (case-insensitive). A missing file or unmatched checkout uses defaults. Invalid matching configuration stops initialization before any writes.

* With `backlog.backend: project_v2`, init skips the Markdown Backlog Issue. Verify the project separately.
* Otherwise, `backlog.issue` takes precedence over `backlog.label`. Init pins the matching open issue if needed. A configured number or custom label must identify exactly one open issue; failed or ambiguous lookups never create a replacement.
* Without a configured number or custom label, init looks for `fabrica:backlog`. Only an empty result creates and pins a new Backlog Issue.

Ruleset options are opt-in. Both modes use `merge.strategy` and `review.required_approvals` (built-in defaults if absent). Choose **one** mode:

* `--print-ruleset` reads the target directory's `.fabrica/config.yml` directly, writes only the canonical `fabrica-default-branch` JSON to stdout and exits without GitHub requests or file writes.
* `--provision-ruleset` adds a human-admin step to normal initialization. It creates or replaces only the exact repository-level `fabrica-default-branch` Ruleset, never an inherited policy. Requires `administration: write` and conflicts with `--skip-github`. With `--dry-run --json`, the `ruleset` item reports `would_create` or `would_update`.

| Modifier                                   | Effect                                                                                                      |
|--------------------------------------------|-------------------------------------------------------------------------------------------------------------|
| `--required-check <context>`               | Repeat for each required status check. `integration_id: null` lets any pool App publish `fabrica/*` checks. |
| `--include-conventional-commits`           | Add an Enterprise commit message rule. With `merge.strategy: merge`, init fails before making changes.      |
| `--ruleset-enforcement <active\|evaluate>` | Default `active`; Enterprise `evaluate` records results without enforcing rules.                            |

### `fabrica doctor`

Runs non-mutating startup diagnostics verifying tool versions (`git`, `gh`, `copilot`), required non-interactive `copilot` CLI flags, decoupled GitHub/Copilot credentials and `$COPILOT_HOME/settings.json`, optional read-only GitHub credentials, `.fabrica/config.yml` precedence and `runner.min_version`, cross-model diversity, target repository resolution, central Backlog Issue discovery, and native GitHub `blocked_by` work-graph capability probing per [ADR 0019](./adrs/0019-native-github-work-graph-and-backlog-backends.md).

Online `trusted_agent_logins` counts distinct [configured peers](#trusted-agent-logins), excluding self. With no peers (including a self-only list), a `[bot]` gets a warning and a non-bot passes. A pass cannot confirm that every machine user is listed.

If the host lacks `blocked_by`, both `fabrica doctor` and `fabrica run` exit `1` under `backlog.dependency_source: native`. Under `merged`, they emit `backlog.capability_unavailable` once and fall back to `table`.

Online `fabrica doctor` and `fabrica run` preflight check whether the runner can publish `fabrica/*` Check Runs ([ADR 0020](./adrs/0020-native-github-checks-api-and-unified-ci-gating.md)). `checks.github_check_runs.mode` controls the `checks_write` diagnostic:

* `auto` (default): A writer App with `checks: write` can publish. A missing grant or a `GH_TOKEN` identity produces `WARN`. The runner continues with PR feedback but does not publish Check Runs.
* `off`: Skip the diagnostic and publication. External CI checks still run.
* `enforce`: Both commands exit `1` if the writer App lacks `checks: write` or the runner uses `GH_TOKEN`. Only a GitHub App can publish.

Commit Status polling is independent. With `checks.include_commit_statuses: true` (default), missing `statuses: read` produces `WARN` even in `enforce` and does not by itself cause a nonzero exit. Look for `statuses_read` on the writer App and `read_only_github_credential` for the shared read-only App. With `checks.include_commit_statuses: false`, both verified Apps report `PASS` with `Commit Status polling disabled`, not proof of a grant.

Online `doctor` and every `run` preflight enforce [ADR 0021](./adrs/0021-server-enforced-governance-rulesets-and-scoped-codeowners.md) `rulesets_audit`. Tier 1 checks active rules on GitHub's default branch, including inherited rules. Missing, contradictory, or unreadable core protections fail with exit `1`, including classic Branch Protection alone and GitHub Free private repositories. The Enterprise `commit_message_pattern` rule is optional.

Tier 2 inspects individual branch and push Rulesets for hazards such as agent bypasses. Inaccessible policies (`403`/`404`) are skipped. Omitted `bypass_actors` means inspection requires ruleset write access, not that the list is empty. Both `doctor` and `pool status` warn about `administration: write` on agent App installations.

```bash
fabrica doctor --log-format pretty
fabrica doctor --json
```

| Flag                      | Description                                                                                                                                                     |
|---------------------------|-----------------------------------------------------------------------------------------------------------------------------------------------------------------|
| `--json`                  | Emit machine-readable JSON diagnostics regardless of `log_format`                                                                                               |
| `--refresh-remote`        | Fetch `origin/main` before loading `.fabrica/config.yml`                                                                                                        |
| `--offline`               | Check local tools and configuration only. Skips GitHub requests, `rulesets_audit` and `delivery_capabilities`; conflicts with `--refresh-remote`.               |
| *(shared override flags)* | `--repo`, `--config`, `--model`, `--reasoning-effort`, `--context-tier`, `--max-ai-credits`, `--max-credits-per-issue`, `--log-format`, `--trusted-agent-login` |

### `fabrica render-prompt`

By default (`--source origin`), this dry run uses synthetic issue and PR text, the ADR index (without summaries), and guides and prompt overrides from the local `origin/<default>` ref. It resolves the branch from `origin/HEAD`, falling back to `main`. `--config` alone does not switch guide sources.
Stage 7 previews use a synthetic empty open-work list, not a live GitHub lookup.

```bash
fabrica render-prompt --stage readiness --issue 42
fabrica render-prompt --stage review --issue 42 --pr 55 --changed-file crates/fabrica-core/src/config.rs
```

| Flag                      | Description                                                                                                                                                     |
|---------------------------|-----------------------------------------------------------------------------------------------------------------------------------------------------------------|
| `--stage <stage>`         | Required key (`readiness`, `implementation`, `review`, `feedback`, `ci_fix`, `conflict_resolution`, `followup`, `decomposition`, `decomposition_critique`)      |
| `--issue <n>`             | Target or synthetic GitHub issue number (default: `1`)                                                                                                          |
| `--pr <n>`                | Optional pull request number for PR-scoped stages                                                                                                               |
| `--changed-file <path>`   | Repeatable path for Stage 4 scoped guides; in fixture mode, adds to `changed_files` for guide and ADR selection                                                 |
| `--source <source>`       | `origin` (default) or `worktree` for guides, ADRs and prompt overrides. Neither value can be specified with `--fixture`.                                        |
| `--fixture <path>`        | Offline, non-production preview with a local JSON issue, worktree guides and ADRs, and built-in templates only.                                                 |
| *(shared override flags)* | `--repo`, `--config`, `--model`, `--reasoning-effort`, `--context-tier`, `--max-ai-credits`, `--max-credits-per-issue`, `--log-format`, `--trusted-agent-login` |

#### Preview an unmerged guide

Save your edit to `crates/AGENTS.md` or `.fabrica/prompts/review.append.md` without committing it. To check both with synthetic issue and PR text, run inside the Git worktree:

```bash
fabrica render-prompt --source worktree --stage review --issue 42 --pr 55 \
  --changed-file crates/fabrica-core/src/config.rs
```

`worktree` reads local files, including untracked edits, from the repository root. It uses the same guide and ADR selection as `--fixture`. For review, this includes ancestor `AGENTS.md` files, `.github/copilot-instructions.md` and instructions whose `applyTo` globs match a changed path. Under `prompts.dir` (default `.fabrica/prompts`), `<stage>.md` replaces the built-in template if present, followed by `common.append.md` and `<stage>.append.md` in that order. Missing guides or overrides never fall back to origin.

Both sources use the usual config lookup: `--config` takes precedence over `origin/<default>:.fabrica/config.yml`, then the local config and built-in defaults. Pass `--config .fabrica/config.yml` to try an uncommitted directory or budget change. Use repository-relative paths for `prompts.dir` and `--changed-file`, without `.` or `..` components. Symlinks in guide or template paths and invalid templates fail without printing a prompt.

Worktree diagnostics on stderr identify `local-worktree (non-production)` and include `prompt.truncated` warnings when content is clipped. Stdout contains only the prompt, which can still mention `origin/<default>`. `fabrica run` has no source switch and never uses worktree guides or overrides in place of default-branch policy.

To supply issue text and exercise ADR citations **without** repository prompt overrides, use `--fixture` instead. From the repository root, run:

```bash
preview=$(mktemp -d)
cat > "$preview/issue.json" <<'JSON'
{
  "issue_title": "Check review suggestions",
  "issue_body": "Follow ADR 0022.\n\n## Subsystems\nagent",
  "issue_comments": ["Check how the change handles multiline suggestions."],
  "changed_files": ["crates/fabrica-core/src/config.rs"]
}
JSON
fabrica render-prompt --stage review --issue 42 --pr 55 \
  --fixture "$preview/issue.json" > "$preview/prompt.md" 2> "$preview/report.json"
cat "$preview/report.json"
```

Check `selection.matched_scoped_guides` for `crates/AGENTS.md` and `.github/instructions/rust.instructions.md`, then look for your edit in `prompt.md`. The explicit citation puts `docs/adrs/0022-native-pull-request-ergonomics.md` first in `selection.packed_adrs` despite its late index position. Try a Markdown path instead of the Rust path to drop the Rust instructions.

`issue_title` and `issue_body` are required nonblank strings. `issue_comments` and `changed_files` are optional arrays of strings. Unknown fields are errors. Use repository-relative paths with `/` separators and no `.` or `..` components. The paths select guides and ADRs; the command does not read changed file contents or generate a diff. PR fields remain synthetic.

Fixture mode reads guides and accepted ADRs from the worktree root (current directory outside Git), including untracked changes. It uses built-in templates without prompt overrides, and skips automatic config lookup; pass `--config .fabrica/config.yml` to exercise local budgets. It never runs Copilot, executes fixture content, contacts GitHub, or changes the checkout. Production Stage 4 still reads policy exclusively from `origin/<default>`.

In fixture mode, **stdout** contains only the shared renderer's prompt. **Stderr** identifies the `local-worktree (non-production)` source, fixture, root, branch, and config in one JSON report. It lists scoped matches before clipping, complete ADRs after packing, section byte counts, `rendered_bytes` (excluding the CLI newline), limits and `truncations`. The index and summaries share `adrs_bytes`; lower it under `prompts.budgets` to inspect omissions. Invalid input exits nonzero with an error instead of a prompt.

### `fabrica pool`

Manages per-agent GitHub App identity pools and the shared strictly read-only context App using GitHub's App Manifest flow and a deterministic Spanish alternating male/female A–Z roster (`Alejandro`, `Beatriz`, `Carlos`, `Daniela`, `Eduardo`, ...) per [ADR 0006](./adrs/0006-github-app-agent-identities.md).

By default, `fabrica pool` stores a reusable shared pool in `~/.config/fabrica/pools/shared/` (mode-`0600` `pool.json` and mode-`0400` `*.pem` keys) with App prefix `<owner>-agent`. Pass `--per-repo` for isolated per-repository pools in `~/.config/fabrica/pools/<owner>-<repo>/`, or override with `--prefix` and `--pool-dir`.

| Subcommand  | Purpose                                                                                                     | Key flags                                                                                                                                                                                                                                                        |
|-------------|-------------------------------------------------------------------------------------------------------------|------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| `roster`    | List Spanish A–Z agent identities and derived GitHub App names                                              | `--repo`, `--org`, `--per-repo`, `--prefix`, `--count <1-26>` (default `3`), `--name <name>`, `--json`                                                                                                                                                           |
| `provision` | Register/install per-agent write Apps plus one shared read-only App (`<prefix>-readonly`) via Manifest flow | `--repo`, `--count <1-26>` (default `3`), `--name <name>`, `--readonly-only`, `--skip-readonly`, `--webhook-url`, `--webhook-secret-file`, `--org`, `--per-repo`, `--prefix`, `--pool-dir`, `--dry-run`, `--open-browser`, `--no-browser`, `--skip-install-wait` |
| `status`    | Verify write Apps and the shared read-only App via `GET /app` and repository installation permissions       | `--repo`, `--config <path>`, `--per-repo`, `--pool-dir`, `--json`                                                                                                                                                                                                |
| `mint`      | Mint a short-lived repository-scoped installation token (`ghs_...`) for one agent or `--name readonly`      | `--name <name\|readonly>` (required), `--repo`, `--per-repo`, `--pool-dir`                                                                                                                                                                                       |
| `env`       | Emit `shell` exports or `dotenv` (`deploy/.env`) variables for agent, read-only App, and optional telemetry | `--name <name>`, `--format <shell\|dotenv>` (default `shell`), `--repo`, `--per-repo`, `--pool-dir`, `--telemetry-api-url <url>`, `--telemetry-ingest-token <token>`, `--no-telemetry`                                                                           |

**Permission policy:** `fabrica pool status --config <path>` reads the specified policy. Select the target with `--repo <owner>/<repo>` (defaults to Git `origin`). Without `--config`, the command uses the current checkout only if its `origin` matches the target case-insensitively. It looks for `.fabrica/config.yml` on the local `origin/<default>` ref first, then in the worktree. With no matching checkout or no config, it uses built-in defaults.

`fabrica pool status` applies the [doctor policy](#fabrica-doctor) to each installation. Missing `checks: write` on any writer means `WARN` in `auto` or exit `1` in `enforce`. `--json` reports `checks_write` only for writers and omits it in `off`. Missing `statuses: read` only warns. With `checks.include_commit_statuses: false`, the report says `Commit Status polling disabled` and JSON omits `statuses_read` for both App roles. Warnings alone exit `0`. See [upgrading existing Apps](./operations.md#upgrade-existing-github-app-permissions).

**Optional webhook:** Only when creating the shared read-only App, pair `--webhook-url <https-url>` (no credentials, query or fragment) with `--webhook-secret-file <absolute-output-path>`. The HTTPS receiver is separate from the local browser redirect. Use an existing Unix directory outside Git checkouts that is not group- or world-writable. The output must be new and distinct from pool metadata and keys. Fabrica creates it atomically with mode `0600`; never pass a secret value. `--dry-run` previews the events offline without creating files. `--skip-readonly` conflicts with these flags. Omit both on reruns and use [App settings for existing Apps or recovery](./operations.md#optional-shared-app-webhook).

`fabrica pool env` automatically emits `FABRICA_TRUSTED_AGENT_LOGINS` with every provisioned write-agent `<slug>[bot]` login from `pool.json` (excluding the shared read-only App) as the [trusted agent roster](#trusted-agent-logins). It omits `FABRICA_TELEMETRY_API_URL` and `FABRICA_TELEMETRY_INGEST_TOKEN` by default so pools stay stateless unless telemetry shipping is explicitly configured. When configured, each value resolves independently in precedence order:

1. Explicit `fabrica pool env` flags (`--telemetry-api-url`, `--telemetry-ingest-token`; prefer environment variables or mode-`0600` `pool.json` over CLI flags for tokens to avoid shell history exposure)
2. Operator environment variables (`FABRICA_TELEMETRY_API_URL`, `FABRICA_TELEMETRY_INGEST_TOKEN`)
3. Optional `"telemetry": { "api_url": "...", "ingest_token": "..." }` section in the local mode-`0600` `pool.json`

Pass `--no-telemetry` to suppress telemetry variables even when present in `pool.json` or the operator environment. In `--format shell`, all values are POSIX single-quoted; `fabrica pool status` reports only the URL and whether an ingest token is configured (never printing the raw token).

```bash
# Preview and provision 4 agents plus the shared read-only context App
fabrica pool roster --count 4
fabrica pool provision --count 4 --dry-run
fabrica pool provision --count 4

# Add only the shared read-only App to an existing pool, or reuse the pool on another repo
fabrica pool provision --readonly-only
fabrica pool provision --repo <owner>/<other-repo> --count 4

# Verify installations and load credentials for a single agent or Compose pool
fabrica pool status
eval "$(fabrica pool env --name alejandro)"
fabrica pool env --format dotenv > deploy/.env
GH_TOKEN="$(fabrica pool mint --name alejandro)" gh api repos/:owner/:repo

# Wire local fabrica-telemetry-api shipping into a single agent or Compose .env
FABRICA_TELEMETRY_API_URL=http://127.0.0.1:8080 \
  FABRICA_TELEMETRY_INGEST_TOKEN="$FABRICA_TELEMETRY_INGEST_TOKEN" \
  fabrica pool env --name alejandro
```

### `fabrica backlog`

Inspect claimable work, manage manual Backlog Issue leases and migrate [ADR 0019](./adrs/0019-native-github-work-graph-and-backlog-backends.md) dependencies.

#### `fabrica backlog capacity`

Run this read-only report in a checkout with current default-branch configuration. It needs GitHub read access to issues and PRs, not telemetry, grooming, a model or new provisioning. It never claims, reorders, labels or edits work.

```bash
fabrica backlog capacity
fabrica backlog capacity --window 60 --json
fabrica backlog capacity --repo example/demo --config policy.yml --backlog-issue 1
```

`--window N` selects the first 1–100 Markdown data rows (default 50), counting malformed rows in the rank. Projects v2 is not supported. `--repo`, `--config` and `--backlog-issue` resolve as for `sync-dependencies`. Without a matching checkout or explicit config, built-in defaults and environment overrides apply. The command does not fetch Git refs.

* **Supply:** `eligible` lists issue numbers in human order, before any capacity cap or subsystem preference. Verify `first_eligible_rank` against the live open issue, empty Owner and assignees, blocking labels, open PR links and `backlog.dependency_source`. Only completed or legacy unspecified closures satisfy dependencies. Outcome text cannot grant eligibility. If the first 50 have no supply, try a larger window before concluding the queue is empty.
* **Slots:** Compare `limits.max_active_backlog_items` with all parseable owners across the table plus distinct open `issue/<n>-…` PR issues not already owned. These are repository slots, not idle agents or an individual runner's pending reservations. `low_inventory` means fewer eligible rows than available slots. A full repository can still have eligible work.
* **Human scenarios:** Sorted by immediate releases, then reachable dependents and backlog order. Each scenario changes only the stated condition. Clearing a label does not unassign or close the issue. A conditional human merge assumes the linked issue closes as completed, not just that somebody approves. Only otherwise eligible direct dependents then become available. Check `shared_blockers` and each row's remaining conditions; a diamond counts each reachable open row once. Do not add scenarios together.
* **Handoffs:** Compare the reported head SHA and GitHub merge state before acting. A conflict or required base update means [repair the stale handoff](./operations.md#repairing-a-stale-human-handoff), not approve that head. Scenarios do not verify review quorum, CI or paired release authority. Missing or ambiguous links and unknown mergeability do not establish a merge action.

One open PR snapshot covers up to 100 PRs. Up to 12 batches of 50 distinct local issues follow dependencies, including rows outside the window; only window rows count toward supply and impact. Connections are limited to 100 entries. Discovery uses at most one label page, with a capability probe for native dependencies and at most one permission lookup per fork PR for trace verification. Reads are not an atomic snapshot. Inspect `warnings`, `rows` and `prerequisite_rows`: incomplete evidence can leave counts, the first rank or slots unknown (`null`), not zero. A fatal configuration, backlog or capability error exits `1`.

Verify offline with `cargo test -p fabrica-github gh::tests::capacity`. The fixtures compare Tier 3 selection, check read-only requests and exercise truncated reads, shared blockers and changing mergeability.

#### `fabrica backlog lock`

Manage the [ADR 0004](./adrs/0004-backlog-schema-parser-and-lock-protocol.md) `refs/fabrica/locks/backlog` lease, **not** the issue body. Replace `./tools/backlog-lock` with `fabrica backlog lock` or `./tools/cli backlog lock` in source checkouts. The old action aliases still work.

```bash
fabrica backlog lock status -R example/demo --gh-user operator --json
fabrica backlog lock acquire -R example/demo --gh-user operator --purpose groom --issue 42 --dry-run
fabrica backlog lock exec -R example/demo --gh-user operator --purpose decompose -- ./reviewed-edit-script
```

* `status` reads the current state (`unlocked`, `locked`, `expired`) and reports the holder, SHA and server-clock time remaining for a held lease.
* `acquire` (alias `lock`) creates an orphan commit and atomically creates the ref. Live contention uses jittered backoff; expired leases are rechecked by SHA after jitter before deletion. Save the returned SHA for this edit.
* `verify` checks the authenticated holder, live SHA and remaining TTL immediately before a write. GitHub's `Date` and `committer.date` govern expiry, not local state or wall time. Missing clock evidence, insufficient time or changed ownership means **do not write**.
* `release` (alias `unlock`) deletes only the matching owned ref and removes matching local state. An already absent ref is a no-op.
* `exec -- <command> [args...]` (alias `with-lock`) acquires, verifies before launch, runs a trusted command directly and attempts SHA-checked release on success, failure, `SIGINT` or `SIGTERM`. It passes the selected `gh` identity and repository, `FABRICA_BACKLOG_LOCK_SHA`, `FABRICA_BACKLOG_LOCK_ID`, `FABRICA_BACKLOG_REPO` and `FABRICA_BACKLOG_STATE_FILE`. Child output is redacted and sent to stderr. The child exit code is propagated; cleanup failure also fails an otherwise successful command. There is no renewal. The child must still [verify immediately before writing and re-read afterward](./operations.md#manual-backlog-edits).

Options:

* `-R, --repo [HOST/]OWNER/REPO` overrides `-r, --remote NAME` (default `origin` in the caller's checkout). Use `--repo` outside Git.
* `-u, --gh-user LOGIN` or `FABRICA_BACKLOG_GH_USER` selects a stored `gh` profile, overriding ambient tokens. Without a named user, `--use-keyring` selects the active stored profile; otherwise the host's environment token takes precedence over the active profile. Use an account with `Contents: write` and `Issues: write`.
* `-p, --purpose` accepts `claim`, `outcome`, `release`, `complete` (default), `decompose` (splits) and `groom` (queue maintenance). `-i, --issue N` records a positive issue number. Both appear in the preview and lock commit.
* `-t, --ttl SECONDS` defaults to 60 (10–300, within the default runner's effective bounds). `--max-attempts N` defaults to 5 on live contention. `--min-remaining-ttl SECONDS` defaults to 10 (0–300). The five-second stale takeover grace is not extra write time.
* `--state-file PATH` defaults to `<git-common-dir>/fabrica-backlog-lock.json`. Use a dedicated path per concurrent operation and specify it outside a checkout. `-s, --sha SHA` overrides saved state for `verify` and `release`; use the full 40-hex SHA from your acquisition, never one copied from `status`. Existing helper state with matching host, repository and ref is accepted.
* `-n, --dry-run` previews mutations without modifying GitHub, saving or removing state, or starting the child. `--json` prints one result on stdout; check the exit status before relying on it.

#### `fabrica backlog sync-dependencies`

Idempotently backfills native GitHub `blocked_by` dependency links from every valid Markdown `Prerequisite` entry in the central Backlog Issue without modifying the Backlog Issue Markdown table. Defaults to dry-run; pass `--apply` to create missing links on GitHub. Exits with code `1` if the target GitHub host does not support native `blocked_by`.

```bash
# Preview missing native blocked_by links (dry-run by default)
fabrica backlog sync-dependencies
fabrica backlog sync-dependencies --json

# Create missing native blocked_by links idempotently without editing the Backlog Issue
fabrica backlog sync-dependencies --apply
```

| Flag                    | Description                                                                                             |
|-------------------------|---------------------------------------------------------------------------------------------------------|
| `--repo <owner>/<name>` | Target GitHub repository (overrides `FABRICA_REPO`, `.fabrica/config.yml`, and git `origin`)            |
| `--config <path>`       | Explicit `.fabrica/config.yml` path (bypasses `origin/<default>` lookup)                                |
| `--backlog-issue <n>`   | Explicit central Backlog Issue number (overrides `backlog.issue` and `fabrica:backlog` label discovery) |
| `--apply`               | Create missing native `blocked_by` edges on GitHub (defaults to dry-run when omitted)                   |
| `--json`                | Emit machine-readable JSON output                                                                       |

### `fabrica version`

Prints the runner `SemVer`, Git commit SHA, target triple, and supported config/telemetry schema versions.

| Flag     | Description                       |
|----------|-----------------------------------|
| `--json` | Emit machine-readable JSON output |

## Telemetry API webhook configuration

`fabrica-telemetry-api` serves `POST /v1/webhooks/github` only when configured for one shared read-only GitHub App. Supply the first three settings together. Flags take precedence over environment variables. Neither polling nor `--migrate-only` needs these settings.

| Flag                    | Environment variable                    | Value                                                                                                                                   |
| ----------------------- | --------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------- |
| `--webhook-app-id`      | `FABRICA_TELEMETRY_WEBHOOK_APP_ID`      | Positive numeric App ID, not the installation or client ID                                                                              |
| `--webhook-secret-file` | `FABRICA_TELEMETRY_WEBHOOK_SECRET_FILE` | Read-only mount of an owner-only, single-line UTF-8 secret file (one final LF or CRLF is removed)                                       |
| `--webhook-repo`        | `FABRICA_TELEMETRY_WEBHOOK_REPOS`       | `INSTALLATION_ID:REPOSITORY_ID:OWNER/NAME` with positive IDs and exact canonical name. Repeat the flag or separate entries with commas. |
| `--webhook-paused`      | `FABRICA_TELEMETRY_WEBHOOK_PAUSED`      | With full configuration, return `404` while continuing recovery (default `false`)                                                       |

Use a persistent SQLite file or PostgreSQL with migrations through `0014`. Provide `FABRICA_GITHUB_READ_APP_ID` matching the webhook App and `FABRICA_GITHUB_READ_APP_KEY_FILE`, or a dedicated `FABRICA_GITHUB_READ_TOKEN` without the App pair. The polling-only `GH_TOKEN` fallback cannot enable delivery. For a custom REST endpoint, `--github-api-base-url` overrides the reconciler's GitHub API base URL. Use only a trusted HTTPS origin or loopback HTTP for testing; the reconciler sends GitHub credentials there.

Each installation must map to one owner and vice versa. Repository IDs and names must be unique. If `--repos` / `FABRICA_TELEMETRY_REPOS` restricts REST, include all webhook repositories. Otherwise REST also discovers repositories from telemetry. Neither REST selection nor a bearer token grants webhook access. See [shared App provisioning](./operations.md#optional-shared-app-webhook) and [webhook rollout and rollback](./operations.md#webhook-rollout-and-rollback) for the paused Compose override, HTTPS proxy, parity tests and recovery checks.

## Environment variables

| Variable                           | Description                                                                                                     |
|------------------------------------|-----------------------------------------------------------------------------------------------------------------|
| `FABRICA_REPO`                     | Target GitHub repository in `<owner>/<name>` form                                                               |
| `FABRICA_BACKLOG_GH_USER`          | Stored `gh` profile for manual Backlog leases (overridden by `--gh-user`)                                       |
| `FABRICA_MODEL`                    | Global Copilot model override across all stages                                                                 |
| `FABRICA_MODEL_<STAGE>`            | Per-stage Copilot model override (overrides `FABRICA_MODEL` and YAML)                                           |
| `FABRICA_REASONING_EFFORT`         | Global reasoning-effort override across all stages                                                              |
| `FABRICA_REASONING_EFFORT_<STAGE>` | Per-stage reasoning-effort override                                                                             |
| `FABRICA_CONTEXT_TIER`             | Global context-tier override across all stages (`default` or `long_context`)                                    |
| `FABRICA_CONTEXT_TIER_<STAGE>`     | Per-stage context-tier override (`default` or `long_context`)                                                   |
| `FABRICA_MAX_AI_CREDITS`           | Per-session Copilot credit ceiling override                                                                     |
| `FABRICA_MAX_CREDITS_PER_ISSUE`    | Cumulative per-issue Copilot credit ceiling override                                                            |
| `FABRICA_LOG_FORMAT`               | Structured log format (`json` or `pretty`)                                                                      |
| `FABRICA_TRUSTED_AGENT_LOGINS`     | Comma-separated [automated pool logins](#trusted-agent-logins). Replaces `agents.trusted_logins`.               |
| `FABRICA_AGENT_APP_ID`             | Per-agent GitHub App ID (must be paired with `FABRICA_AGENT_APP_KEY_FILE`)                                      |
| `FABRICA_AGENT_APP_KEY_FILE`       | Path to mode-`0400` per-agent GitHub App PEM private key                                                        |
| `GH_TOKEN`                         | Per-agent machine-user PAT fallback when GitHub App identity is not configured (never passed to Copilot stages) |
| `FABRICA_GITHUB_READ_APP_ID`       | Shared read-only GitHub App ID for live read-only `gh` queries inside Copilot stages                            |
| `FABRICA_GITHUB_READ_APP_KEY_FILE` | Path to mode-`0400` shared read-only GitHub App PEM private key                                                 |
| `FABRICA_GITHUB_READ_TOKEN`        | Read-only fine-grained PAT (`github_pat_...`) fallback; classic (`ghp_`) and OAuth (`gho_`) tokens are rejected |
| `COPILOT_HOME`                     | Isolated Copilot CLI state directory (must not be `~/.copilot`; requires `settings.json` sandbox auth disabled) |
| `COPILOT_GITHUB_TOKEN`             | Headless Copilot Requests PAT decoupled from `GH_TOKEN` (provisions an ephemeral per-stage `COPILOT_HOME`)      |
| `FABRICA_TELEMETRY_API_URL`        | Base URL of `fabrica-telemetry-api` for batched HTTP event/metric shipping and live runner heartbeats           |
| `FABRICA_TELEMETRY_INGEST_TOKEN`   | Bearer token authenticating runner telemetry ingestion requests to `FABRICA_TELEMETRY_API_URL`                  |
| `FABRICA_TELEMETRY_READ_TOKEN`     | Separate read bearer for [idle and CI wakeups](#idle-discovery-wakeups) with `fabrica run --wakeup-url`         |
| `FABRICA_TELEMETRY_SPOOL_DIR`      | Override directory for bounded per-`(repo, agent)` on-shutdown NDJSON telemetry spool files                     |
| `FABRICA_INSTANCE_LOCK_DIR`        | Override directory for same-host `(repo, agent)` advisory instance lock files                                   |
| `FABRICA_RUNNER_LEASE_ENABLED`     | Override `locks.runner_lease_enabled` (`true` or `false`); disable only for isolated single-host testing        |
| `FABRICA_GITHUB_API_BASE_URL`      | Override GitHub REST API base URL used by `fabrica pool` (default: `https://api.github.com`)                    |

## Exit codes

| Code | Meaning                                                                                                                 |
|------|-------------------------------------------------------------------------------------------------------------------------|
| `0`  | Command succeeded or `fabrica run` shut down cleanly on `SIGTERM`/`SIGINT`                                              |
| `1`  | Failed preflight (including capability or governance checks), invalid arguments/configuration, or fatal runtime error   |
| `75` | `--exit-on-main-update`: `origin/main` advanced ahead of the runner's baseline commit (consumed by `./tools/run-agent`) |
| `78` | Duplicate runner instance only: another runner holds the `(repo, agent)` singleton lock                                 |

`./tools/run-agent` retries exit `1` after `--retry-delay` but stops without retrying exit `78` (see [ADR 0013](./adrs/0013-runner-process-lifecycle-singleton-locking-and-supervision.md)).
