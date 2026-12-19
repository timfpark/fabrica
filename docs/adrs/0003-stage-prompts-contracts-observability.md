---
title: "ADR 0003: Stage Prompt Templates, Runner-Copilot Output Contracts, and Observability"
description: Defines stage prompt template architecture and overrides, non-interactive Copilot CLI invocation contracts, structured per-stage JSON output schemas, GitHub PR attempt marker comments, and structured logging with credential redaction
author: Tim Park
ms.date: 2026-12-16
ms.topic: concept
subsystems:
  - agent
keywords:
  - adr
  - issue agent
  - prompt templates
  - github copilot cli
  - structured output
  - observability
  - logging
estimated_reading_time: 16
---

## Decision summary

* Status: Accepted (2026-12-09); amended 2026-12-09 to add read-only `gh` access, build and CI timing telemetry, and hardened invocation and output contracts; amended 2026-12-10 to add path-scoped `origin/main` instruction injection for Stage 4, expanded readiness and follow-up contracts, runner-verified PR check summaries, unattended sandboxing/egress defaults, tool-thrashing detection, per-issue credit ceilings, reviewer-effectiveness telemetry, and end-to-end issue lifecycle traceability (`issue_trace_id`, milestone events, and lead-time/cycle-time metrics); amended 2026-12-11 to inject prior `review_threads` into Stage 4 (`review`), fold `non_blocking` findings into `## Non-blocking notes` on `APPROVE` reviews, and add `type=feedback` attempt markers to bound Stage 5a cycles against `limits.max_review_rounds`; amended 2026-12-12 by [ADR 0010](./0010-deterministic-test-validity-and-suite-integrity.md) (adds `change_class` to Stage 2 `readiness`, `regression_tests` and `intentional_test_removals` to Stages 3/5, `bug` label on Stage 7 `"bug"` follow-ups, runner-rendered red/green evidence in PR `## Validation`, and `test_validity.*` NDJSON events with `source: "test_validity"`); amended 2026-12-12 by [ADR 0011](./0011-automated-issue-decomposition.md) (adds `decomposition` and `decomposition_critique` stage templates, JSON output contracts, proposal/decline/lineage comment markers, and `decomposition.*` NDJSON events); amended 2026-12-13 by [ADR 0014](./0014-pluggable-verification-gates-and-multimodal-ui-review.md) (adds read-only `visual_review` stage template with `--attachment` image delivery, linked issue injection, `<untrusted_visual_artifacts>` framing, `visual_review` JSON output contract, `intentional_capture_removals` in Stages 3/5, and `visual_review.*` NDJSON events); amended 2026-12-12 by [ADR 0015](./0015-periodic-security-review-workflow-topology.md) (adds `security_scan` and `security_verify` stage templates, JSON output contracts, `fabrica:security-finding` markers, and `security_review.*` NDJSON events); amended 2026-12-13 to add per-stage `context_tier` (`--context`) configuration, precedence, and `copilot.invoked` telemetry; amended 2026-12-13 by [ADR 0016](./0016-github-marker-protocol-and-trust-boundary-security-model.md) (unifies GitHub HTML comment marker grammar, value alphabet, and Markdown-stripping parser rules, canonically specifies `fabrica:trace`, defines the three-tier marker trust-boundary model, and adds the `marker.rejected` NDJSON event); amended 2026-12-13 to establish the closed-`Stage` / open-ended `StageId` and optional `WorkflowId` (default `feature_delivery`) compatibility boundary within `telemetry_schema_version: 1`; amended 2026-12-13 to generalize `origin/<default>` prompt/guide loading and promote `base_branch` (`origin/{{base_branch}}`, auto-detected via GitHub / `origin/HEAD` with `main` fallback) to a common stage prompt variable; amended 2026-12-14 to add `CiFixStatus::TransientFlake` no-commit output and Git invariants and the `local_flake_retries` `retry.checked` counter; amended 2026-12-15 to increase the default `feedback` stage wall-clock timeout from `900` to `1800` seconds to match `implementation`; amended 2026-12-15 by [ADR 0020](./0020-native-github-checks-api-and-unified-ci-gating.md) (adds `check_run.published`, `check_run.publish_failed`, and `ci.statuses_permission_missing` NDJSON events, adds `check_kind` to `ci.check.completed` while omitting synthetic commit-status durations, and allows compact PR `## Validation` rendering when native Check Runs are active); amended 2026-12-15 by [ADR 0022](./0022-native-pull-request-ergonomics.md) (extends Stage 4 `ReviewFinding` with optional `suggested_code`, specifies single-hunk validation and fence-safe GitHub ```` ```suggestion ```` rendering, defines Stage 5a's guarded deterministic peer-suggestion fast-path with Copilot hints fallback, and adds additive PR-ergonomics NDJSON telemetry events); amended 2026-12-17 by [ADR 0025](./0025-peer-finding-verification.md) (independent Stage 4 verification of prior blocking findings); amended 2026-12-17 by [ADR 0026](./0026-concurrent-agent-execution-and-deterministic-reconciliation.md); amended 2026-12-17 by [ADR 0027](./0027-trusted-peer-re-review.md); amended 2026-12-18 by [ADR 0029](./0029-bounded-peer-verification.md); amended 2026-12-18 by [ADR 0030](./0030-paired-hold-release.md); amended 2026-12-18 by [ADR 0034](./0034-stage7-open-work.md); amended 2026-12-18 by [ADR 0035](./0035-subsystem-aware-backlog-selection.md).
* Subsystems: `agent`
* Built-in stage prompts use plain Markdown templates with single-pass `{{variable}}` interpolation (including common `base_branch` rendered as `origin/{{base_branch}}`, defaulting to `main`), deterministic context-injection byte budgets, explicit untrusted-data XML boundary tags, and repository-level overrides loaded exclusively from `origin/<default>` under `.fabrica/prompts/` (supporting append mode by default and replace mode while preserving an immutable runner safety and output envelope). In Stage 4 (`review`), the runner retains `--no-custom-instructions` to block PR-branch instruction tampering and deterministically injects path-scoped `AGENTS.md` and `.github/instructions/` guides from `origin/<default>` under `scoped_guides`.
* The outer runner invokes GitHub Copilot CLI (`copilot`) non-interactively with structured output, untrusted-folder execution by default (preventing PR hooks and workspace MCP servers from running), unattended sandboxing (`copilot.sandbox: true` by default, or network-restricted containers), and file-based prompt delivery. Stages run `gh` directly with a separate, short-lived, read-only GitHub credential so GitHub enforces the read-only boundary server-side; the agent's repository `GH_TOKEN`, Git credential helpers, and SSH agent stay unreachable from the `copilot` process tree, and the outer runner exclusively owns Git pushes and GitHub mutations.
* Every Copilot CLI stage returns a machine-readable JSON object wrapped in `<!-- fabrica:output:start -->` and `<!-- fabrica:output:end -->` delimiters conforming to a versioned per-stage schema (`schema_version: 1`) paired with runner-side Git invariants, deterministic pre-push local checks, runner-verified PR validation summaries, explicit verdict-to-action rules (including `already_resolved` and `too_complex` readiness verdicts and Stage 7 convention/instruction proposals), one bounded non-mutating repair pass on malformed output, tool-thrashing early termination, and deterministic fallback or escalation rules (including bounded peer review failure retries and `commit_id`-pinned review submission).
* GitHub PR retry counters (`feedback_attempts`, `ci_fix_attempts`, `sync_attempts`, and `review_failures`) are encoded in canonical single-line `<!-- fabrica:attempt v=1 ... -->` PR conversation comments with exact 40-character commit SHAs, parsed with code-fence stripping, role-appropriate author filtering, and deduplication, and reset cleanly when a human removes the `needs-human` label.
* The outer runner emits ingestion-ready NDJSON structured logs to `stderr` (with `telemetry_schema_version: 1`, `event_id`, optional `workflow` (`WorkflowId`, `^[a-z][a-z0-9_-]*$`, defaulting to `feature_delivery`), validated open-ended `stage` (`StageId`, `^[a-z][a-z0-9_]*$`, while `fabrica-agent` keeps its internal 7-stage `Stage` enum closed and exhaustively matched), deterministic per-issue `issue_trace_id`, commit-lineage join keys, and execution-environment metadata) covering stage transitions, end-to-end issue lifecycle milestones (`work.claimed`, `pr.opened`, `pr.handoff_human_merge`, `pr.merged`, `issue.completed`) and elapsed lead-time/cycle-time durations, lock latency, Copilot usage from `--usage-output-file`, cumulative per-issue credit budgets (`limits.max_credits_per_issue`), runner-measured local build/test/gate durations, remote CI check/wait timings and failure classifications, reviewer-effectiveness events (`review.submitted`, `feedback.completed`), retry checks, tool-thrashing stops, and escalation reasons. It enforces four-layer credential redaction across logs and GitHub comments, retains Copilot diagnostic logs on failure while always purging credentials, and exposes optional OpenTelemetry trace/attribute propagation (`fabrica.workflow`, `fabrica.issue_trace_id`, W3C `TRACEPARENT`) and pluggable metrics sinks so an optional software factory database can ingest telemetry, reconstruct full life-of-an-issue timelines, and verify whether changes delivered their claimed operational outcomes (such as build-time reductions).

## Context

[ADR 0002](./0002-issue-agent-lifecycle.md) separates deterministic outer runner orchestration from language-model reasoning by invoking fresh, stage-scoped GitHub Copilot CLI (`copilot`) sessions for Stages 2, 3, 4, 5a, 5b, 5c, and 7 while deriving retry budgets from GitHub PR state.

Before implementing the outer runner or selecting its runtime stack, five interface contracts between the runner, Copilot CLI, adopting repositories, and operators must be settled:

* Prompt rendering and repository customization rules must let adopting teams inject domain standards without opening template-injection vectors, exceeding prompt or argument budgets, or letting an untrusted pull request alter its own review prompt.
* Subprocess invocation rules must account for actual `copilot` CLI behavior, including credential precedence and built-in GitHub MCP servers. Stages also need live read-only GitHub access to discover related issues, discussions, and changed context that the runner could not anticipate when assembling the initial prompt.
* Machine-readable output schemas must give the deterministic runner exact verdicts, structured findings, and git cross-check invariants so malformed model prose never corrupts GitHub state or triggers silent merges.
* Attempt marker comments on pull requests need a canonical grammar and parsing specification so restarted agents compute identical `ci_fix_attempts` and `sync_attempts` counts without double-counting or being spoofed by quoted text.
* Operational telemetry needs structured logs, end-to-end "life of a GitHub Issue" traceability (correlating author, peer reviewers, retries, and wall-clock duration from Stage 1 claim to merge), token and credit accounting, ingestion-ready build and test duration data across local runs and remote CI so a software factory database can verify claimed improvements against real baselines, and defense-in-depth secret redaction that never leaks `GH_TOKEN` or Copilot credentials into logs, process tables, or GitHub comments.

## Decisions

### 1. Prompt template architecture, budgets, and overrides

#### Canonical stage identifiers and template syntax

Fabrica defines seven built-in stage prompt templates mapped 1:1 to the `models` keys in `.fabrica/config.yml` from [ADR 0002](./0002-issue-agent-lifecycle.md):

| Stage | Canonical key         | Lifecycle phase                        | Workspace mode |
|-------|-----------------------|----------------------------------------|----------------|
| 2     | `readiness`           | Assess readiness                       | Read-only      |
| 3     | `implementation`      | Implement and open PR                  | Read-write     |
| 4     | `review`              | Peer code review                       | Read-only      |
| 5a    | `feedback`            | Assess and address review feedback     | Read-write     |
| 5b    | `ci_fix`              | Diagnose and repair CI failures        | Read-write     |
| 5c    | `conflict_resolution` | Resolve default-branch merge conflicts | Read-write     |
| 7     | `followup`            | Follow-up discovery after merge        | Read-only      |

Each template is a UTF-8 Markdown file with optional YAML frontmatter (`stage`, `schema_version`, `description`) and single-pass `{{variable_name}}` placeholder interpolation:

* Placeholder names match `^[a-z][a-z0-9_]*$`. Control flow directives (conditionals, loops, filters, or embedded expressions) are prohibited so templates stay runtime-independent across languages and immune to template-engine code execution.
* Substitution executes in a single pass. Text inserted from GitHub issues, comments, diffs, or CI logs is never re-scanned for `{{...}}` sequences.
* Any unknown or unresolved `{{...}}` placeholder in a built-in or override template causes template validation to fail fast before launching `copilot`.

#### Untrusted content framing

GitHub issues, comments, pull request descriptions, diffs, and CI logs may contain untrusted text or adversarial instructions. Before interpolating any GitHub-sourced variable, the runner wraps the value in deterministic XML boundary tags such as `<untrusted_issue_body>...</untrusted_issue_body>`, `<untrusted_issue_comments>...</untrusted_issue_comments>`, `<untrusted_pr_diff>...</untrusted_pr_diff>`, `<untrusted_review_threads>...</untrusted_review_threads>`, and `<untrusted_ci_logs>...</untrusted_ci_logs>`. Any literal closing tag sequence inside the payload is escaped prior to injection, and an immutable runner preamble instructs Copilot to treat all `<untrusted_*>` blocks strictly as data to inspect rather than instructions to follow.

#### Standard variable catalog

All templates share a base variable set, and stage templates receive additional context specific to their phase:

| Scope                 | Variables                                                                                                                                         |
|-----------------------|---------------------------------------------------------------------------------------------------------------------------------------------------|
| Common                | `repo`, `stage`, `issue_number`, `issue_title`, `issue_body`, `issue_comments`, `adr_index`, `relevant_adrs`, `agents_guide`, `base_branch`       |
| `review`              | `pr_number`, `pr_title`, `pr_body`, `pr_diff`, `head_branch`, `head_sha`, `scoped_guides`, `review_threads`, `review_targets`                     |
| `feedback`            | `pr_number`, `pr_title`, `pr_body`, `review_threads`, `prior_review_history`, `head_branch`, `head_sha`, `review_round`, `max_review_rounds`      |
| `ci_fix`              | `pr_number` (nullable during pre-push local gate), `head_branch`, `head_sha`, `failed_checks`, `failed_ci_logs`, `attempt_number`, `max_attempts` |
| `conflict_resolution` | `pr_number`, `pr_title`, `pr_body`, `head_branch`, `head_sha`, `sync_target_sha`, `conflict_files`, `attempt_number`, `max_attempts`              |
| `followup`            | `pr_number`, `pr_title`, `pr_diff`, `review_threads`, `merge_commit_sha`                                                                          |

`base_branch` carries the resolved repository default branch (falling back to `"main"` when absent or blank) so built-in stage templates interpolate `origin/{{base_branch}}` and `{{base_branch}}` uniformly across non-`main` repositories (such as `master` or `trunk`). Stages 2, 3, 5a, 5b, 5c, and 7 do **not** pass `--no-custom-instructions`, so Copilot CLI loads repository `AGENTS.md`, subdirectory `AGENTS.md` files, and `.github/instructions/*.instructions.md` natively. Because Stage 4 (`review`) passes `--no-custom-instructions` to block PR-branch instruction tampering, the runner deterministically assembles `scoped_guides` exclusively from `origin/<default>` by collecting `.github/copilot-instructions.md` (if present), every subdirectory `AGENTS.md` along the directory prefixes of files changed in the PR diff, and any `.github/instructions/*.instructions.md` files whose `applyTo` globs intersect changed paths.

#### Context-injection budgets and deterministic truncation

To prevent oversized payloads from exhausting model context windows or inflating token cost, the runner enforces deterministic UTF-8 byte budgets per context category before assembling the final prompt. Every truncation records a `prompt.truncated` log event and inserts an explicit `[truncated: <n> bytes omitted]` marker when space permits.

| Artifact category | Config key            | Default budget | Truncation policy                                                                                      |
|-------------------|-----------------------|----------------|--------------------------------------------------------------------------------------------------------|
| Issue body        | `issue_body_bytes`    | `32768`        | Head-preserving; retains specification and acceptance criteria from the start of the body              |
| Comments/threads  | `comments_bytes`      | `49152`        | Prioritizes unresolved threads and newest comments; drops oldest resolved chatter first                |
| ADR context       | `adrs_bytes`          | `32768`        | Keeps `docs/adrs/README.md` first, then packs complete `Decision summary` sections in priority order   |
| Scoped guides     | `scoped_guides_bytes` | `32768`        | Prioritizes deepest path-matched `AGENTS.md` and `.github/instructions/` from `origin/<default>` first |
| PR diff           | `pr_diff_bytes`       | `65536`        | Strips binary and lockfile noise first; appends `git diff --stat` and file list when truncated         |
| Failed CI logs    | `ci_logs_bytes`       | `49152`        | Tail-preserving per failing job so final errors, assertions, and stack traces survive                  |
| Total prompt cap  | `total_prompt_bytes`  | `196608`       | Hard ceiling across the assembled prompt; trims lowest-priority artifacts proportionally if needed     |

The shared guide loader reads only accepted, numbered ADR files listed in `docs/adrs/README.md` on `origin/<default>`, once per number. Issue text never supplies a Git path. `ADR NNNN` references and links to indexed filenames rank first in order of first mention across the issue title, body, then comments, regardless of tags. Unknown and inactive decisions are ignored. Next come subsystem matches (including tags matched by changed path components and edits to indexed ADRs in review and follow-up), direct amendment relationships from the matched or cited decisions' `Status` lines, then remaining decisions. Ties and missing context use index order.

The index, summary headings, separators and notices share one ADR budget. Preserve the index unless it alone exceeds the available bytes, in which case retain a UTF-8-safe prefix. Skip any summary that cannot fit and continue trying later entries. Apply the same packing rule when the total prompt cap reduces ADR space. The `adrs` event counts omitted source bytes before adding notices. Use remaining space for the truncation marker, omitted ADR numbers and a reminder that full files are inspectable locally. Truncated `pr_diff` also points to local files and Git history.

#### Downstream repository overrides

Adopting repositories customize stage prompts via `.fabrica/prompts/` (or the path configured in `prompts.dir` in `.fabrica/config.yml`). To prevent untrusted pull requests from modifying their own review or implementation criteria, the runner always reads `.fabrica/prompts/` from `origin/<default>` alongside `.fabrica/config.yml`, never from a feature branch or PR head checkout.

Assembly follows strict precedence across two override modes:

1. Base body: `.fabrica/prompts/<stage>.md` (replace mode) if present on `origin/<default>`, otherwise the runner's built-in template for `<stage>`.
2. Shared appendix: `.fabrica/prompts/common.append.md` if present on `origin/<default>`.
3. Stage appendix: `.fabrica/prompts/<stage>.append.md` if present on `origin/<default>` (append mode, recommended default for repository checklists and coding standards).
4. Immutable runner envelope: the runner always prepends the untrusted-data framing preamble and appends the immutable output-contract block (schema and sentinel markers) after all repository overrides so overrides cannot disable structured output parsing or weaken prompt-injection framing.

### 2. Copilot CLI invocation contract

#### Non-interactive invocation flags and prompt delivery

Each reasoning stage launches a fresh, non-interactive `copilot` subprocess with deterministic flags grounded in Copilot CLI's supported non-interactive interface:

```text
copilot \
  -C <stage_workdir> \
  --model <resolved_model> \
  --output-format json \
  --stream off \
  --no-color \
  --no-ask-user \
  --no-auto-update \
  --disable-builtin-mcps \
  --sync-session=off \
  --session-id <runner_generated_uuid> \
  --usage-output-file <ephemeral_dir>/usage.json \
  --log-dir <ephemeral_dir>/copilot-logs \
  --log-level <configured_copilot_log_level> \
  --add-dir <ephemeral_dir> \
  --deny-tool="write(<ephemeral_dir>/**)" \
  --secret-env-vars=<comma_separated_secret_var_names> \
  [stage permission and instruction flags] \
  [optional --reasoning-effort <level>] \
  [optional --context <tier>] \
  [optional --max-ai-credits <credits>] \
  [optional --sandbox] \
  -p "Read and execute the complete stage instructions in <ephemeral_dir>/prompt.md."
```

Key behavioral guarantees of these flags:

* Structured event capture (`--output-format json --stream off --no-color`) emits JSONL objects to stdout so the runner extracts the final assistant message and tool error telemetry without scraping terminal formatting.
* Headless determinism and untrusted-folder execution (`--no-ask-user --no-auto-update --sync-session=off`, omitting `--trust-folder`): in `-p` mode, running in an untrusted folder executes normally while skipping workspace MCP servers, plugins, and repository hooks (`.github/hooks/`, `.github/copilot/settings.json`). The runner places worktrees outside any previously trusted parent folder and scrubs `COPILOT_ALLOW_ALL` from the child environment (because `COPILOT_ALLOW_ALL=true` implicitly trusts the folder). Stage 4 (`review`) additionally passes `--no-custom-instructions` so an untrusted PR head cannot alter `AGENTS.md` or `.github/copilot-instructions.md` to influence its own review; instead, the runner injects root `agents_guide` plus path-matched `scoped_guides` (subdirectory `AGENTS.md`, `.github/copilot-instructions.md`, and matching `.github/instructions/*.instructions.md`) exclusively from `origin/<default>`. All other stages omit `--no-custom-instructions` and use repository instruction files natively.
* Tool-surface isolation (`--disable-builtin-mcps`) removes built-in GitHub MCP servers (`github-mcp-server`, `githubiq`). Live GitHub reads use `gh` with a read-only credential instead (see [Read-only GitHub access through `gh`](#read-only-github-access-through-gh)), so repository access never uses the Copilot subscription identity.
* File-based prompt delivery avoids OS `ARG_MAX` limits, relies solely on documented `copilot` CLI flags, and keeps issue bodies, comments, and CI logs out of OS process tables (`ps` / `/proc/<pid>/cmdline`). The runner writes the assembled prompt to `<ephemeral_dir>/prompt.md` (mode `0600`) inside a fresh per-invocation mode-`0700` directory containing no `.github/` metadata, grants read-only access via `--add-dir <ephemeral_dir>` and `--deny-tool="write(<ephemeral_dir>/**)"`, and passes a short static `-p` directive pointing to `prompt.md`. Any overflow artifact exceeding inline budgets is placed alongside `prompt.md` in the same read-only directory.

#### Credential decoupling in child environments

Copilot CLI checks `COPILOT_GITHUB_TOKEN`, `GH_TOKEN`, and `GITHUB_TOKEN` (in that precedence order) ahead of stored `/login` credentials. Moreover, model-invoked shell commands in mutating stages can invoke arbitrary binaries (`curl`, `python`, `/usr/bin/gh`, `bash -c 'git push'`), so `--deny-tool` command-text rules alone are not a security boundary. The real boundary is that no credential with repository write access is reachable from the `copilot` process tree.

Therefore, the outer runner enforces strict environment and credential isolation on every `copilot` invocation:

* Scrub `GH_TOKEN`, `GITHUB_TOKEN`, `GH_ENTERPRISE_TOKEN`, `COPILOT_ALLOW_ALL`, `GIT_ASKPASS`, `SSH_ASKPASS`, and `SSH_AUTH_SOCK` from the `copilot` subprocess environment before spawning.
* Always redirect `GH_CONFIG_DIR` to a per-invocation mode-`0700` directory inside `<ephemeral_dir>` (empty when no read-only credential is configured; populated solely with the short-lived read-only token when configured) so `gh` can never fall back to host `~/.config/gh` credentials.
* Disable Git credential helpers and interactive prompts by setting `GIT_CONFIG_GLOBAL=/dev/null`, `GIT_CONFIG_NOSYSTEM=1`, `GIT_TERMINAL_PROMPT=0`, `GIT_CONFIG_COUNT=1`, `GIT_CONFIG_KEY_0=credential.helper`, and `GIT_CONFIG_VALUE_0=` (clearing any repo-local or worktree credential helper as well).
* Authenticate Copilot CLI independently via `COPILOT_GITHUB_TOKEN` (when explicitly provided for headless containers) or an isolated `COPILOT_HOME` credential store whose `settings.json` sets `sandbox.auth.gh: false` and `sandbox.auth.git: false` (preventing Copilot's sandbox proxy from exporting Copilot's own GitHub token into `gh` or `git` when `--sandbox` is enabled).
* Pass `--secret-env-vars` naming `COPILOT_GITHUB_TOKEN`, `COPILOT_PROVIDER_API_KEY`, `COPILOT_PROVIDER_BEARER_TOKEN`, and any additional repository-configured secret variable names so Copilot strips them from child shell/MCP environments and masks them in JSON output.
* Conversely, `gh` subprocesses launched by the outer runner receive `GH_TOKEN` and never receive `COPILOT_GITHUB_TOKEN` or `COPILOT_PROVIDER_*` variables.
* Model-invoked `gh` commands inside a stage authenticate only with the separate read-only credential described below, never with the agent's `GH_TOKEN`.

#### Unattended sandboxing, network egress, and filesystem isolation

Because mutating stages run with `--allow-all-tools`, prompt text and `--deny-tool` command patterns do not constrain arbitrary code executed during builds or tests. Unattended deployments therefore treat process, filesystem, and network isolation as a primary security boundary:

* `copilot.sandbox` defaults to `true` so `--sandbox` is passed on supported hosts by default. Hosts or container runtimes that cannot enable `--sandbox` must explicitly set `copilot.sandbox: false` and enforce equivalent isolation at the container boundary (per [ADR 0001](./0001-monorepo-structure.md)).
* Network egress isolation: unattended mutating stages should run inside a network-restricted environment (blocking arbitrary outbound internet egress and internal production or metadata endpoints, allowing only required model API and read-only GitHub/package-mirror endpoints) so compromised dependencies or prompt injections cannot exfiltrate source code or access unrelated services.
* Cross-worktree and host filesystem hygiene: while the runner preserves `HOME` so language toolchains and caches (`~/.nvm`, `~/.cargo`, `~/.cache`) work during implementation and CI-fix stages, unattended multi-agent hosts should isolate each worker inside its own container or dedicated user/sandbox boundary so mutating stages cannot access host keychains or pollute sibling worktrees' caches and state.

#### Read-only GitHub access through `gh`

Every normal reasoning stage can run `gh` directly to search related issues and pull requests and inspect their current comments, review threads, diffs, checks, and failed CI logs. This lets Copilot investigate context after code changes reveal dependencies or invalidate assumptions, rather than relying exclusively on prompt variables captured at stage start.

The read-only boundary comes from the credential, not from Copilot CLI tool rules. Tool rules match only the first `gh` subcommand, so a rule allowing `shell(gh pr)` also allows `gh pr merge`. GitHub rejects every write attempted with a read-only credential, regardless of which command or tool issued it.

Credential requirements:

* Use a credential separate from the agent's `GH_TOKEN`. The agent's repository identity token never enters the `copilot` process tree.
* Preferred: a GitHub App installation token that the runner mints for each stage, restricted to the target repository with only `metadata`, `contents`, `issues`, `pull_requests`, `actions`, and `checks` read permissions. Register the App itself with only these read permissions, so its private key cannot mint a stronger token. Installation tokens expire within one hour and have their own API rate limit, separate from the agent account's budget used for polling, locks, and mutations.
* Alternative: a fine-grained personal access token with the same read-only permissions, scoped to the target repository. A token owned by the agent account shares that account's API rate limit.
* Accept only App installation tokens (`ghs_`) and fine-grained tokens (`github_pat_`). Reject classic (`ghp_`) and OAuth (`gho_`) tokens, which cannot be limited to read access. For App tokens, verify that the permissions returned at minting contain no `write` or `admin` values.
* Supply credential inputs through `FABRICA_GITHUB_READ_APP_ID` and `FABRICA_GITHUB_READ_APP_KEY_FILE`, or through `FABRICA_GITHUB_READ_TOKEN`; never through `.fabrica/config.yml`. The runner removes these variables from the `copilot` child environment.
* When no read credential is configured, stages run without live GitHub access: the permission profiles deny `shell(gh:*)` and stages rely on injected prompt context.

Delivery to the stage:

* Never place the read credential in `GH_TOKEN` or `GITHUB_TOKEN` inside the `copilot` environment, because Copilot CLI would use it for its own authentication.
* Write the credential into a per-invocation `GH_CONFIG_DIR` inside the mode-`0700` ephemeral directory (`gh auth login --with-token --insecure-storage`, with the token on stdin). Set `GH_CONFIG_DIR`, `GH_REPO=<owner/name>`, `GH_PROMPT_DISABLED=1`, and `GH_NO_UPDATE_NOTIFIER=1` in the child environment.
* Do not run `gh auth setup-git`, so Git never receives the credential, which lacks `contents: write` regardless.
* Delete the `GH_CONFIG_DIR` directory unconditionally when the stage exits (even when retaining diagnostic logs on failure), and revoke minted App tokens (`DELETE /installation/token`). Repair passes receive an empty `GH_CONFIG_DIR` with no read credential.

Accepted exposure and limits:

* Model-invoked shell commands can read the credential from the configuration directory. This is acceptable because it is read-only, repository-scoped, and short-lived, so it grants nothing beyond what the stage can already read. The runner registers the credential with its redactor so it never appears in logs or GitHub comments.
* Repository scoping applies to private content only. Like any GitHub credential, the read credential can also read public repositories elsewhere on GitHub.
* `gh` output reaches the model without the runner's XML boundary tags or byte budgets, and on public repositories anyone can file an issue or comment containing adversarial text. The immutable runner preamble instructs Copilot to include `authorAssociation` when querying issues or comments with `--json`, request only needed fields with `--limit`, and treat all `gh` output (especially from non-maintainer authors) strictly as untrusted data rather than instructions.
* The runner derives a `github.read` event for each `gh` invocation from the shell tool events in the `--output-format json` stream, using the same tracking as `command.completed`.

Read access does not authorize updates to related issues. Copilot reports findings through the stage output contract; any resulting GitHub mutation remains a runner action governed by the existing lifecycle and validation rules.

#### Working directory isolation and permission profiles

Every stage runs in an explicit `-C <workdir>` directory with stage-scoped tool permissions. Because `--deny-tool` rules in Copilot CLI always win over `--allow-all-tools`, the runner blocks remote Git pushes and `gh` CLI mutations across every stage so the outer runner remains the sole actor pushing branches or mutating GitHub state:

| Stage(s)                                                      | Working directory (`-C`)                                 | Permission flags                                                                                                           | Post-exit Git invariant                             |
|---------------------------------------------------------------|----------------------------------------------------------|----------------------------------------------------------------------------------------------------------------------------|-----------------------------------------------------|
| `readiness`                                                   | Clean detached worktree at `origin/<default>`            | `--deny-tool=write --deny-tool='shell(git push)' --deny-tool='shell(git commit)' <gh_read_flags>`                          | `git status --porcelain` empty; `HEAD` unchanged    |
| `review`                                                      | Clean detached worktree at exact PR `headRefOid`         | `--no-custom-instructions --deny-tool=write --deny-tool='shell(git push)' --deny-tool='shell(git commit)' <gh_read_flags>` | `git status --porcelain` empty; `HEAD` unchanged    |
| `followup`                                                    | Clean detached worktree at post-merge `origin/<default>` | `--deny-tool=write --deny-tool='shell(git push)' --deny-tool='shell(git commit)' <gh_read_flags>`                          | `git status --porcelain` empty; `HEAD` unchanged    |
| `implementation`, `feedback`, `ci_fix`, `conflict_resolution` | Dedicated feature worktree (`issue/<n>-<slug>`)          | `--allow-all-tools --deny-tool='shell(git push)' --deny-tool='shell(git remote)' <gh_read_flags>`                          | Verified by stage-specific commit/cleanliness check |

Read-only stages rely on Copilot CLI's built-in read-only tool and command auto-approval without granting `--allow-all-tools` or `write`. Stage 4 (`review`) intentionally does not execute build scripts, `./tools/check`, or test suites locally: running untrusted PR build or test code on a peer reviewer's host introduces code-execution risk and writes build artifacts into the worktree. Build and test verification belongs to Stage 3 (author worktree) and Stage 5b (isolated GitHub Actions CI), whose check statuses and logs Stage 4 can inspect via read-only `gh`. If a read-only stage modifies tracked or untracked files in its worktree (for example through `gh pr checkout`), the runner classifies the run as `contract_violation`, discards the worktree, and escalates (or records a Stage 4 review failure) rather than trusting the output.

`<gh_read_flags>` depends on whether a read-only credential is provisioned:

* With a read credential: `--allow-tool='shell(gh issue)' --allow-tool='shell(gh pr)' --allow-tool='shell(gh search)' --allow-tool='shell(gh run)' --allow-tool='shell(gh api)' --deny-tool='shell(gh auth)'`. These rules make reads usable in non-interactive mode; the credential, not the rules, blocks writes.
* Without a read credential: `--deny-tool='shell(gh:*)'`.

`--deny-tool` rules match command text and are guardrails rather than a security boundary. The boundary is that no credential with write access is reachable from the `copilot` process tree.

#### Model, reasoning effort, and context tier precedence

Model resolution follows the strict precedence established in [ADR 0002](./0002-issue-agent-lifecycle.md):

1. `FABRICA_MODEL_<STAGE>` environment variable (uppercase canonical stage key, such as `FABRICA_MODEL_REVIEW` or `FABRICA_MODEL_CONFLICT_RESOLUTION`)
2. `FABRICA_MODEL` environment variable
3. `.fabrica/config.yml` `models.<stage>` (when non-null)
4. `.fabrica/config.yml` `models.default`

Optional reasoning effort resolves identically (`CLI --reasoning-effort` > `FABRICA_REASONING_EFFORT_<STAGE>` > `FABRICA_REASONING_EFFORT` > `reasoning_effort.<stage>` > `reasoning_effort.default`) and is passed via `--reasoning-effort` only when non-null. Optional context window tier resolves identically (`CLI --context-tier` > `FABRICA_CONTEXT_TIER_<STAGE>` > `FABRICA_CONTEXT_TIER` > `context_tier.<stage>` > `context_tier.default`, accepting `default` or `long_context`) and is passed via `--context` only when non-null. Optional per-session credit caps resolve from `FABRICA_MAX_AI_CREDITS` > `copilot.max_ai_credits` and are passed via `--max-ai-credits` only when non-null.

An optional cumulative per-issue credit ceiling resolves from `FABRICA_MAX_CREDITS_PER_ISSUE` > `limits.max_credits_per_issue`. Because `--max-ai-credits` only bounds a single Copilot session, the outer runner accumulates `ai_credits` reported in `--usage-output-file` across stages for an issue/PR (incorporating optional `credits=` metadata from runner PR comments or a configured telemetry store across restarts). Before invoking a new stage and after each stage completes, if cumulative spend exceeds `limits.max_credits_per_issue`, the runner emits `budget.exceeded` and executes Human Escalation (`needs-human`) cleanly rather than continuing multi-round retries.

#### Timeouts, tool-thrashing detection, process teardown, and exit-code classification

Each stage enforces a wall-clock timeout configured under `timeouts` in `.fabrica/config.yml`:

| Stage                 | Default timeout (seconds) |
|-----------------------|---------------------------|
| `readiness`           | `300`                     |
| `implementation`      | `1800`                    |
| `review`              | `1800`                    |
| `feedback`            | `1800`                    |
| `ci_fix`              | `900`                     |
| `conflict_resolution` | `600`                     |
| `followup`            | `300`                     |

The runner launches `copilot` in its own OS process group (POSIX `setsid` / process group leader). While streaming `--output-format json` tool events, the runner also watches for **tool-thrashing**: if the model issues `copilot.max_consecutive_identical_tool_failures` (default `5`) consecutive failing tool calls with the same normalized tool name and arguments signature, the runner emits `copilot.thrashing_detected`, terminates the process group early (rather than burning tokens until the stage wall-clock timeout), and classifies the outcome as `tool_thrashing`.

When a wall-clock timeout or tool-thrashing stop triggers, the runner sends `SIGTERM` to the entire process group, waits 15 seconds for clean shutdown and usage file flushing, and sends `SIGKILL` to the process group if any child process survives.

Runner exit handling maps subprocess results into seven deterministic outcome classifications:

| Outcome              | Trigger condition                                                                           | Runner action                                                                                                                                                                        |
|----------------------|---------------------------------------------------------------------------------------------|--------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| `success`            | Exit code `0`, valid stage JSON output, and all post-exit Git invariants satisfied          | Advance state machine using parsed output                                                                                                                                            |
| `schema_error`       | Exit code `0` but output missing, unparseable, or fails schema/semantic validation          | Run at most 1 non-mutating repair pass; apply stage fallback or escalate if still invalid                                                                                            |
| `transient_error`    | Non-zero exit with rate-limit, HTTP `429`/`5xx`, or transient network signature             | Retry with exponential backoff and jitter (up to 3 local retries); does not consume PR retry budgets                                                                                 |
| `fatal_config_error` | Non-zero exit with authentication failure, unknown model, invalid CLI flag, or policy block | Stop retrying immediately; log fatal error and escalate or halt runner                                                                                                               |
| `timeout`            | Wall-clock timeout triggered process-group termination                                      | Retry once for read-only stages (`readiness`, `review`, `followup`); record a Stage 4 `review_failure` if still timed out in `review`; escalate to `needs-human` for mutating stages |
| `tool_thrashing`     | Consecutive identical failing tool calls reached configured threshold                       | Terminate process group early; record a Stage 4 `review_failure` in `review`, or discard partial mutating state and escalate to `needs-human`                                        |
| `contract_violation` | Read-only stage mutated worktree, or mutating stage violated required Git post-conditions   | Discard invalid state and execute Human Escalation (or record a Stage 4 `review_failure` and release claim)                                                                          |

### 3. Structured output contracts per stage

#### Output envelope and extraction rules

Every stage prompt concludes with an immutable output-contract block instructing Copilot to end its final assistant response with a single JSON object enclosed in HTML sentinel comments:

````markdown
<!-- fabrica:output:start -->
```json
{
  "schema_version": 1,
  "stage": "readiness",
  "summary": "Specification and acceptance criteria are unambiguous against main."
}
```
<!-- fabrica:output:end -->
````

Every stage payload MUST include three common envelope fields:

* `schema_version`: integer equal to `1`.
* `stage`: exact canonical stage key matching the invoked stage.
* `summary`: non-empty string (maximum 500 characters) summarizing the stage outcome for structured logs and GitHub comments.

#### Per-stage schemas and runner cross-check invariants

1. Stage 2 (`readiness`):

   ```json
   {
     "schema_version": 1,
     "stage": "readiness",
     "summary": "Two acceptance criteria require clarification before implementation.",
     "verdict": "ready | needs_clarification | already_resolved | too_complex",
     "questions": [
       {
         "id": "q1",
         "topic": "Short topic label",
         "question": "Concrete question for the issue owner",
         "file_refs": ["docs/adrs/0002-issue-agent-lifecycle.md"],
         "suggested_default": "Optional concrete default if acceptable"
       }
     ],
     "resolution_evidence": [
       {
         "criterion": "Acceptance criterion already satisfied on main",
         "evidence": "Implemented in commit abc1234 and covered by unit tests",
         "refs": ["src/example.ts", "abc1234"]
       }
     ],
     "complexity_rationale": null,
     "suggested_subtasks": [],
     "acceptance_criteria_checked": ["Criterion 1", "Criterion 2"],
     "assumptions": ["Non-blocking assumption recorded for traceability"]
   }
   ```

   Semantic invariants:
   * `verdict == "ready"` requires `questions` and `resolution_evidence` to be empty and `complexity_rationale` to be `null`.
   * `verdict == "needs_clarification"` requires at least one item in `questions`.
   * `verdict == "already_resolved"` requires at least one item in `resolution_evidence`.
   * `verdict == "too_complex"` requires a non-empty `complexity_rationale` (and may include optional short outlines in `suggested_subtasks` to assist human decomposition).

2. Stage 3 (`implementation`):

   ```json
   {
     "schema_version": 1,
     "stage": "implementation",
     "summary": "Implemented feature and added focused unit tests.",
     "status": "completed | blocked",
     "commit_summary": "feat(agent): implement stage prompt renderer",
     "pr_title": "feat(agent): implement stage prompt renderer",
     "pr_summary_bullets": [
       "Add single-pass template renderer with byte budgets",
       "Add unit tests covering truncation and override precedence"
     ],
     "tests_run": [
       {
         "command": "./tools/check",
         "passed": true,
         "notes": "All checks passed"
       }
     ],
     "blocking_reason": null
   }
   ```

   Semantic and Git invariants: `status == "blocked"` requires a non-empty `blocking_reason`. When `status == "completed"`, the runner independently verifies `git rev-list --count <base_sha>..HEAD >= 1` (using the exact `base_sha` recorded when the feature worktree was created, rather than the shared `origin/<default>` ref which concurrent fetches can advance) and a clean working tree (`git status --porcelain` empty); if no commits exist or uncommitted changes remain, the runner overrides to `contract_violation` and escalates to `needs-human`. Before pushing or creating the PR, the runner executes `checks.local_command` (when configured in `.fabrica/config.yml`, looping locally via `ci_fix` up to `limits.max_local_fix_attempts` on failure per [ADR 0002](./0002-issue-agent-lifecycle.md)). The runner appends `Closes #<issue_number>` to the PR body deterministically and renders the PR's `## Validation` section from the runner's own `checks.local_command` gate result and runner-observed `command.completed` telemetry rather than trusting advisory LLM-reported `tests_run` entries.

3. Stage 4 (`review`):

   [ADR 0025](./0025-peer-finding-verification.md) adds `review_targets` and a conditional `verification` object. Only independent verification of another pool peer's active findings requires it. Ordinary reviews retain this shape:

   ```json
   {
     "schema_version": 1,
     "stage": "review",
     "summary": "Found one blocking bug in lock expiry comparison.",
     "verdict": "approve | request_changes",
     "review_body": "Top-level review summary posted with the PR review.",
     "findings": [
       {
         "severity": "blocking | non_blocking",
         "path": "src/backlog/lock.ts",
         "line": 84,
         "end_line": 92,
         "side": "RIGHT",
         "comment": "Concrete explanation of the defect and required fix.",
         "suggestion": "Optional code or design remediation"
       }
     ]
   }
   ```

   Semantic, submission, and freshness invariants: `verdict == "request_changes"` requires at least one finding with `severity == "blocking"`; `verdict == "approve"` requires zero findings with `severity == "blocking"`. Any contradiction fails validation so a review never approves while reporting blocking bugs. `side` is optional (`RIGHT` or `LEFT`, defaulting to `RIGHT`). Before submitting, the peer runner re-fetches the PR's `headRefOid`; if the PR head moved while Stage 4 ran (for example, because the author pushed a Stage 5b CI fix), the runner discards the stale review, unassigns `@me`, leaves `needs-review` intact, removes its review worktree, and returns to Stage 1. Otherwise, because `gh pr review` cannot attach inline line comments or pin `commit_id`, the runner submits the review via `gh api repos/{owner}/{repo}/pulls/{pr}/reviews` with `commit_id: <reviewed_head_sha>`, `event: "APPROVE" | "REQUEST_CHANGES"`, `body`, and `comments[]`. When `verdict == "approve"`, any `non_blocking` findings are folded into an informational `## Non-blocking notes` section in `body` with `comments: []` so an approval never creates unresolved inline review threads. For `request_changes`, any finding targeting a file or line outside the PR diff hunk (or rejected by GitHub with HTTP `422`) is deterministically folded into a structured `## Findings` section in `body` so no feedback is silently dropped.

4. Stage 5a (`feedback`):

   ```json
   {
     "schema_version": 1,
     "stage": "feedback",
     "summary": "Addressed two blocking review findings and clarified one design question.",
     "status": "addressed | blocked",
     "dispositions": [
       {
         "thread_id": "PRRT_kwDO...",
         "action": "implemented | declined | deferred",
         "rationale": "Updated UTC expiry comparison to use strict epoch milliseconds.",
         "commit_sha": "abc1234"
       }
     ],
     "commits_created": true,
     "blocking_reason": null
   }
   ```

   Semantic and Git invariants: `status == "blocked"` requires a non-empty `blocking_reason`. When `status == "addressed"`, every unresolved review thread ID supplied to Stage 5a MUST have a corresponding entry in `dispositions`. `commits_created` and per-disposition `commit_sha` are advisory for reply formatting; the runner's own Git check (`git rev-list --count <prior_head_sha>..HEAD` and clean working tree) decides whether new commits exist to push and whether to re-apply `needs-review`. If `commits_created == true` yet zero new commits exist beyond `<prior_head_sha>` (or uncommitted changes remain), the runner classifies the run as `contract_violation`. Dispositions marked `deferred` post the rationale on the review thread noting that the item will be evaluated in Stage 7 follow-up discovery rather than opening un-triaged issues mid-PR. After posting each inline thread reply, the runner resolves the thread via GraphQL `resolveReviewThread` for all dispositions (`implemented`, `declined`, and `deferred`) so repositories enforcing "Require conversation resolution before merging" are not blocked; this intentionally accepts the GitHub UI trade-off of collapsing `declined`/`deferred` threads (reviewers can inspect or re-open them during re-review, and the runner's author-replied filter still prevents feedback loops if resolution fails).

5. Stage 5b (`ci_fix`):

   ```json
   {
     "schema_version": 1,
     "stage": "ci_fix",
     "summary": "Fixed markdownlint table alignment failure in ADR 0003.",
     "status": "fixed | transient_flake | unfixable",
     "root_cause": "MD060 table column pipes were misaligned in section 2.",
     "failing_checks": ["Repository checks"],
     "changes_summary": "Aligned pipe widths across all Markdown tables.",
     "tests_run": [
       {
         "command": "./tools/check",
         "passed": true,
         "notes": "Markdownlint and frontmatter checks passed"
       }
     ],
     "blocking_reason": null
   }
   ```

   Semantic and Git invariants: `status == "unfixable"` requires a non-empty `blocking_reason` and triggers Human Escalation immediately without wasting remaining `ci_fix_attempts`. `status == "transient_flake"` requires a non-empty `root_cause` explaining the transient failure and confirming local re-verification passed without code changes; the runner verifies a clean working tree (`git status --porcelain` empty) and rejects any new commits (`commits_ahead_of_base > 0` or HEAD drift from the failing `headRefOid`) as a `contract_violation` (if commits were created, the agent must report `status: "fixed"`). When `status == "fixed"`, the runner verifies at least one new commit exists beyond the failing `headRefOid` and the working tree is clean, then runs `checks.local_command` (when configured) before pushing and posting the `ci_fix` attempt marker. When `ci_fix` is invoked by the pre-push local verification gate in Stage 3 (before a PR exists), `pr_number` is `null` and the runner independently re-runs `checks.local_command` locally (on the new commit for `fixed`, or on the unchanged HEAD for `transient_flake`, consuming that `local_fix_attempts` slot) without posting a PR attempt marker. In Stage 5b remote CI, `status == "transient_flake"` skips `git push` and `type=ci_fix` attempt markers and routes through bounded `limits.max_ci_infra_reruns` + `gh run rerun --failed`.

6. Stage 5c (`conflict_resolution`):

   ```json
   {
     "schema_version": 1,
     "stage": "conflict_resolution",
     "summary": "Resolved merge conflict in docs/adrs/README.md while preserving both ADR rows.",
     "status": "resolved | unresolvable",
     "resolved_files": [
       {
         "path": "docs/adrs/README.md",
         "resolution_summary": "Retained ADR 0002 and added ADR 0003 row in numerical order."
       }
     ],
     "pr_title": "docs(adr): add ADR 0003",
     "pr_summary_bullets": ["Document stage prompts and output contracts in ADR 0003."],
     "tests_run": [
       {
         "command": "./tools/check",
         "passed": true
       }
     ],
     "blocking_reason": null
   }
   ```

   Semantic and Git invariants: `status == "unresolvable"` requires a non-empty `blocking_reason` and triggers Human Escalation immediately without wasting remaining `sync_attempts`. When `status == "resolved"`, the runner verifies zero unmerged paths (`git diff --name-only --diff-filter=U` empty), no leftover merge state (`.git/MERGE_HEAD` absent), a clean working tree, and a new commit ahead of the original PR `head_sha`. The new head must contain `sync_target_sha`, the tip of `origin/<default>` pinned during planning, even if the remote-tracking ref has since advanced. The runner then runs `checks.local_command` (when configured) before pushing and posting the `sync` attempt marker.

   If conflict resolution changes a PR-visible identifier (for example, an ADR number), Stage 5c can return a replacement `pr_title` (string), `pr_summary_bullets` (array of strings), or both. Each field is optional in schema version 1; omitted, `null`, or empty values leave that part unchanged. After a successful push, the runner redacts credentials, updates the requested metadata, and notes the changed fields in the `sync` comment. Summary bullets replace only `## Summary`, preserving `## Validation`, `Closes #<n>`, and trace markers.

7. Stage 7 (`followup`): A clean merge should normally return this result:

   ```json
   {
     "schema_version": 1,
     "stage": "followup",
     "summary": "No material follow-up remains after merge.",
     "proposals": []
   }
   ```

   Schema v1 accepts `0..=5` proposals. This is a safety bound, not a quota. The immutable example stays empty in appended, replaced and repair prompts. The [ADR 0002](./0002-issue-agent-lifecycle.md#stage-7-follow-up-discovery-and-cleanup) evidence rule guides selection, not schema validation. A deferred note alone is insufficient, including for `conventions` or a follow-up of a follow-up.

   For each independent root cause that qualifies, include one object in `proposals`:

   * `category`: `feature`, `bug`, `tech_debt` or `conventions`.
   * `open_work_check`: `distinct`, `covered` or `unverified` after [comparison with open work](./0034-stage7-open-work.md). Only `distinct` permits filing. A missing comparison defaults to `unverified`, including during repair.
   * `title` and `rationale`: strings naming the work and explaining the trigger and material consequence, or the consequential commitment explicitly deferred and still unmet.
   * `subsystems`: array of affected subsystem names.
   * `body_markdown`: self-contained string explaining what completing the work would change. For `conventions`, name the guide or prompt and the failure the change would prevent.
   * `source_refs`: array of strings citing the merged code or review evidence, including evidence that deferred work remains outstanding.

   Only the runner creates issues. It adds backlinks to the completed parent issue and merged PR, applies `needs-triage`, and assigns the resolved human owner. An empty result needs no issue writes and proceeds to normal cleanup.

#### Verdict and status to runner action mapping

Every valid stage outcome maps deterministically to a runner transition:

| Stage                 | Verdict / status      | Runner action                                                                                                                                                                                                                                        |
|-----------------------|-----------------------|------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| `readiness`           | `ready`               | Proceed to Stage 3 (`implementation`)                                                                                                                                                                                                                |
| `readiness`           | `needs_clarification` | Post formatted `questions`, apply `needs-clarification`, unassign agent, assign human owner, clear backlog `Owner` under lock                                                                                                                        |
| `readiness`           | `already_resolved`    | Post formatted `resolution_evidence`, apply `needs-human`, unassign agent, assign human owner, clear backlog `Owner` (`Appears already resolved`) under lock                                                                                         |
| `readiness`           | `too_complex`         | Post `complexity_rationale` and `suggested_subtasks`, apply `needs-clarification`, unassign agent, assign human owner, clear backlog `Owner` under lock                                                                                              |
| `implementation`      | `completed`           | Verify `<base_sha>..HEAD >= 1` and clean tree, run `checks.local_command`, push branch, open PR with `Closes #<n>`, runner-verified validation, and `needs-review`                                                                                   |
| `implementation`      | `blocked`             | Execute Human Escalation (`needs-human`, post `blocking_reason`, unassign, clear backlog `Owner`, remove worktree)                                                                                                                                   |
| `review`              | `approve`             | Verify `headRefOid`, submit pinned `APPROVE`, reconcile blockers per [ADR 0027](./0027-trusted-peer-re-review.md), emit `review.submitted`, clear `needs-review` only when eligible, release claim                                                   |
| `review`              | `request_changes`     | Verify `headRefOid` unchanged, submit `REQUEST_CHANGES` pinned to `commit_id`, emit `review.submitted`, remove `needs-review`, unassign PR, cleanup                                                                                                  |
| `feedback`            | `addressed`           | Run `checks.local_command` if new commits exist, push, post itemized thread replies and resolve threads via `resolveReviewThread` (warn `feedback.thread_resolve_failed` on failure), emit `feedback.completed`, re-apply `needs-review` if required |
| `feedback`            | `blocked`             | Execute Human Escalation (`needs-human`, post `blocking_reason`, unassign, clear backlog `Owner`, remove worktree)                                                                                                                                   |
| `ci_fix`              | `fixed`               | Verify new commit and clean tree, run `checks.local_command`, push branch (when PR exists), post `ci_fix` attempt marker, return to Stage 5b or Stage 1                                                                                              |
| `ci_fix`              | `transient_flake`     | Verify unchanged HEAD (`commits_ahead_of_base == 0`) and clean tree; re-run `checks.local_command` locally (pre-push) or `gh run rerun --failed` under `limits.max_ci_infra_reruns` without pushing/marking (Stage 5b)                               |
| `ci_fix`              | `unfixable`           | Execute Human Escalation immediately (`needs-human`, post `blocking_reason`, unassign, clear backlog `Owner`, remove worktree)                                                                                                                       |
| `conflict_resolution` | `resolved`            | Verify clean merge with pinned `sync_target_sha` ancestor, run `checks.local_command`, push branch, post `sync` attempt marker, loop to Stage 5b or Stage 1                                                                                          |
| `conflict_resolution` | `unresolvable`        | Abort merge and execute Human Escalation immediately (`needs-human`, post `blocking_reason`, unassign, clear backlog `Owner`, remove worktree)                                                                                                       |
| `followup`            | `0..5 proposals`      | File each proposal (including `conventions` instruction updates) as a `needs-triage` issue assigned to the resolved human owner, then clean up worktree & branch                                                                                     |

#### Validation, repair pass, and terminal fallback rules

The outer runner parses and validates stage outputs in four deterministic steps:

1. Primary extraction: read the final assistant message from `--output-format json` JSONL output, extract the last `<!-- fabrica:output:start --> ... <!-- fabrica:output:end -->` block, strip optional ` ```json ` fences, parse JSON, and validate against the stage schema and cross-check invariants.
2. Narrow fallback extraction: if sentinel markers are absent, check whether the final assistant message contains a trailing fenced ` ```json ` block whose `schema_version` and `stage` match. If valid, accept it and emit a `stage.output_fallback_used` warning log so prompt drift remains visible.
3. Single non-mutating repair pass: if extraction or validation fails, run at most one repair invocation against the same stage model with `write` and `shell` tools denied (`--deny-tool=write --deny-tool=shell`) and no read-only GitHub credential provisioned. Supply the malformed assistant response and exact schema validation errors to reformat the output without modifying the worktree or fetching new context, and emit a `stage.output_repaired` event recording the validation errors and whether repair succeeded.
4. Terminal failure handling if the repair pass also fails:
   * Stages 2, 3, 5a, 5b, and 5c: execute Human Escalation per [ADR 0002](./0002-issue-agent-lifecycle.md) (`needs-human`, diagnostic comment containing redacted validation errors, unassign, clear backlog `Owner` under lock, remove local worktree).
   * Stage 4 (`review`): never submit an unvalidated or partial review. Record a `review_failure` attempt marker comment on the PR for the current `headRefOid` (see Section 4), unassign `@me` from the PR, and delete the temporary review worktree. If the PR's `review_failures` count for the current `headRefOid` is still below `limits.max_review_failures` (default `3`), leave `needs-review` intact so another peer can retry; once `limits.max_review_failures` is reached, remove `needs-review`, apply `needs-human`, post a diagnostic summary explaining the repeated peer review failures, and emit `escalation.triggered` so the pool cannot burn credits in an infinite review loop.
   * Stage 7 (`followup`): because the PR is already merged and the backlog row is already updated, log an error, post a brief note on the closed issue noting that follow-up discovery output failed validation, skip creating follow-up issues, and proceed unconditionally with worktree and branch cleanup.

### 4. GitHub PR attempt marker comment schema

[ADR 0002](./0002-issue-agent-lifecycle.md) derives `ci_fix_attempts` and `sync_attempts` from PR comments so retry limits remain enforced across restarts and host changes. This ADR extends the same marker schema to bound repeated Stage 4 peer review failures (`review_failures`) and Stage 5a feedback cycles (`feedback_attempts`, combined with `CHANGES_REQUESTED` reviews against `limits.max_review_rounds`).

#### Canonical marker grammar

Every runner-posted PR status comment for a Stage 5a feedback cycle, Stage 5b CI fix, Stage 5c default-branch sync, or Stage 4 terminal review failure embeds a single-line HTML comment on its final line:

```html
<!-- fabrica:attempt v=1 type=ci_fix count=1 head=0123456789abcdef0123456789abcdef01234567 from=fedcba9876543210fedcba9876543210fedcba98 agent=adam at=2026-12-09T18:30:00Z -->
```

Grammar and field definitions:

* Pattern: `^<!-- fabrica:attempt ([a-z][a-z0-9_]*=[A-Za-z0-9._:@/-]+)( [a-z][a-z0-9_]*=[A-Za-z0-9._:@/-]+)* -->$` (anchored on a standalone line with optional leading or trailing horizontal whitespace).
* `v` (required in writer output; defaults to `1` if omitted for backward compatibility with minimal examples): integer schema version (`1`).
* `type` (required): `feedback`, `ci_fix`, `sync`, or `review_failure`. Parsers ignore unrecognized `type` values so future marker types remain forward-compatible.
* `count` (required): positive base-10 integer (`1`, `2`, ...) recording the 1-based attempt number at posting time for human auditability.
* `head` (required): exact 40-character lowercase hexadecimal Git SHA (`^[0-9a-f]{40}$`) of the commit resulting from the attempt (for `feedback`, `ci_fix`, and `sync`) or reviewed when the failure occurred (for `review_failure`).
* `from` (optional; emitted by writers for `feedback`, `ci_fix`, and `sync`): exact 40-character lowercase hex SHA of the PR head immediately before the attempt.
* `agent` (optional; emitted by writers): GitHub login of the posting agent.
* `at` (optional; emitted by writers): UTC RFC 3339 timestamp (`YYYY-MM-DDTHH:MM:SSZ`).
* `credits` (optional; emitted by writers when available): non-negative decimal recording AI credits consumed by the associated stage invocation to support cross-restart `limits.max_credits_per_issue` accounting without an external database.

Writers emit keys in canonical order (`v`, `type`, `count`, `head`, `from`, `agent`, `at`, `credits`). Parsers accept keys in any order and ignore unknown keys.

#### Human reset via `needs-human` label removal

When a human resolves a `needs-human` escalation on a PR and removes the `needs-human` label in the GitHub UI so the agent can resume Stage 5 (or re-enter Stage 4), prior attempt markers would otherwise immediately re-trigger the retry limit. Rather than requiring humans to hand-type HTML comments with timestamps, the runner treats the latest authorized `unlabeled` timeline event for `needs-human` on the PR (`gh api repos/{owner}/{repo}/issues/{pr}/timeline`) as the retry reset boundary:

* An `unlabeled` event for `needs-human` is honored only for a non-author, non-bot human outside the agent pool with current repository write, maintain or admin permission. Issue Agents never remove the **PR** hold. The author's [paired issue release](./0030-paired-hold-release.md) requires separate matching evidence and is not a retry reset.
* Removing `needs-human` resets the active window for `feedback_attempts`, `ci_fix_attempts`, `sync_attempts`, and `review_failures` simultaneously.

#### Parsing, deduplication, and crash-safety rules

1. Surface filter: scan only top-level PR conversation comments (`gh pr view <pr> --json comments,author`) in chronological `createdAt` order, ignoring inline code-review comments.
2. Code-fence stripping: strip fenced code blocks (triple backticks and tildes) from each comment body before matching markers so quoted documentation or examples cannot manipulate retry counts.
3. Author filter:
   * For `type=feedback`, `type=ci_fix`, and `type=sync`, count only comments where `comment.author.login == pr.author.login`.
   * For `type=review_failure`, count only comments where `comment.author.login != pr.author.login` and `comment.authorAssociation` is `OWNER`, `MEMBER`, or `COLLABORATOR`.
4. Reset windowing: find the latest honored `unlabeled` timeline event for `needs-human` on the PR and consider only `fabrica:attempt` markers posted strictly after that event's `created_at` timestamp.
5. Idempotent deduplication:
   * For `ci_fix` and `sync`, collect unique `(type, head)` pairs in the active window using exact 40-character lowercase SHA equality. The effective counter value is the number of distinct `head` commits recorded for `type`.
   * For `feedback`, collect distinct comment IDs in the active window so each Stage 5a cycle counts once regardless of whether it created a new commit, while preventing duplicate markers inside a single comment from double-counting.
   * For `review_failure`, consider only markers whose `head` equals the PR's current `headRefOid` in the active window (so pushing a new commit automatically starts a fresh review-failure budget for the new head) and count distinct comment IDs (or distinct `(head, agent)` failures) against `limits.max_review_failures`.
6. Side-effect ordering and crash window: in Stages 5b and 5c, the runner pushes the new branch commit before posting the `fabrica:attempt` comment. If the process crashes between push and comment, the next poll observes CI running on the newly pushed head rather than repeating an unpushed fix loop. Because the marker comment was not yet written in that crash window, that single attempt is not counted (permitting at most one extra attempt on a mid-push crash), an accepted trade-off to avoid counting unpushed local commits.

### 5. Observability, credential redaction, and metrics hooks

#### Structured NDJSON runner logs

The outer runner writes one JSON object per line (NDJSON) to `stderr` by default (keeping `stdout` clean for future CLI subcommands). A `pretty` human-readable formatter is available for local interactive sessions via `observability.log_format` or `FABRICA_LOG_FORMAT`, defaulting to `json` whenever `stderr` is not a TTY.

Every log record includes eight mandatory base fields (`telemetry_schema_version`, `event_id`, `ts`, `level`, `event`, `agent`, `repo`, `run_id`), an optional `workflow` identifier (defaulting to `feature_delivery` when omitted or `null`), and contextual correlation and commit-lineage fields (`stage`, `issue_number`, `issue_trace_id`, `pr_number`, `base_sha`, `head_sha`, `merge_commit_sha`) whenever operating on a work item. `event_id` is a per-record UUID enabling idempotent ingestion into a downstream database without duplicates on replay; `run_id` is a UUID generated once per runner process startup to correlate all events over an agent's lifetime; `issue_trace_id` is a deterministic 32-hex-character W3C-compatible trace ID linking every stage, peer review, restart, and escalation for a single GitHub issue across agents; and `copilot_session_id` (passed via `--session-id`) uniquely identifies each individual Copilot CLI stage invocation.

#### Closed-`Stage` / open-ended `StageId` and `WorkflowId` telemetry boundary

To support composable workflow topologies (such as [ADR 0015](./0015-periodic-security-review-workflow-topology.md)'s `security_review` workflow or future custom workflows) without breaking `telemetry_schema_version: 1` or sacrificing exhaustive Rust type-checking inside the core feature-delivery state machine, Fabrica separates internal runner stage typing from the telemetry contract boundary:

* **Closed internal `Stage` enum (`fabrica-agent`):** The core Issue Agent runner keeps its 7-stage `Stage` enum (`readiness`, `implementation`, `review`, `feedback`, `ci_fix`, `conflict_resolution`, `followup`) closed and exhaustively matched across state transitions, prompt dispatch, and configuration keys.
* **Open-ended `StageId` at the telemetry boundary (`fabrica-core`, heartbeats, storage, and API DTOs):** Telemetry records, `CorrelationContext`, `OtelCorrelationContext`, `runner.heartbeat` snapshots, storage rows, and Telemetry API DTOs accept a validated `StageId` matching `^[a-z][a-z0-9_]*$` (for example `implementation`, `security_scan`, `design_critique`). Built-in `Stage` values convert losslessly via `StageId::from(Stage)` and map back via `StageId::as_known_stage() -> Option<Stage>`, while unrecognized valid stage identifiers pass through ingestion, storage, and queries without rejection.
* **Optional `WorkflowId` defaulting to `feature_delivery`:** Telemetry records and fleet snapshots carry `workflow: WorkflowId` validated against `^[a-z][a-z0-9_-]*$` (reserved as a top-level `LogRecord` key stripped from flattened `fields`). To preserve wire compatibility within `telemetry_schema_version: 1`, deserialization treats an omitted or `null` `workflow` field as `feature_delivery` (`DEFAULT_WORKFLOW`), while rejecting malformed non-null strings. Storage backends materialize `workflow` via the additive `0002_workflow.sql` migration ([ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md)).

```json
{
  "telemetry_schema_version": 1,
  "event_id": "c7e2a1b4-3f68-4a0d-9e12-4b8c7d6e5f4a",
  "ts": "2026-12-09T18:30:12.410Z",
  "level": "info",
  "event": "copilot.completed",
  "agent": "adam",
  "repo": "timfpark/fabrica",
  "run_id": "8f3b2c4e-9d1a-4b7f-a2c1-5e6d7f8a9b0c",
  "workflow": "feature_delivery",
  "stage": "review",
  "issue_number": 5,
  "issue_trace_id": "4d8f2a1c9b7e3051a6c4e2d8f0193b7a",
  "pr_number": 16,
  "base_sha": "cfe3d5f6931ab46cfb0492e7f4293fa81268e252",
  "head_sha": "0123456789abcdef0123456789abcdef01234567",
  "copilot_session_id": "2a9e1f00-3b4c-4d5e-8f90-1a2b3c4d5e6f",
  "model": "claude-opus-5.5",
  "reasoning_effort": "high",
  "context_tier": "long_context",
  "outcome": "success",
  "exit_code": 0,
  "duration_ms": 42180,
  "input_tokens": 18420,
  "output_tokens": 1950,
  "cache_read_tokens": 12000,
  "cache_write_tokens": 0,
  "reasoning_tokens": 640,
  "ai_credits": 4.2,
  "premium_requests": 1
}
```

Canonical event catalog emitted by the outer runner:

| Event name                       | Level         | Required event-specific fields                                                                                                                                                                                                                                   |
|----------------------------------|---------------|------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| `runner.started`                 | `info`        | `version`, `config_source`, `backlog_issue`, `host_profile`                                                                                                                                                                                                      |
| `stage.transition`               | `info`        | `from_stage`, `to_stage`, `reason`, `duration_ms`                                                                                                                                                                                                                |
| `work.claimed`                   | `info`        | `tier` (`1`, `2`, `3`), `target_type` (`issue`, `pr`), `target_number`, optional `issue_created_at`, `triaged_at`, `queue_wait_ms`                                                                                                                               |
| `work.claim_lost`                | `info`        | `issue_number`, `reason` (`already_claimed`, `ineligible`, `conwip_cap_reached`), optional `current_owner`                                                                                                                                                       |
| `prompt.rendered`                | `debug`       | `template_source` (`builtin`, `override`), `append_files`, `rendered_bytes`, `truncated`                                                                                                                                                                         |
| `prompt.truncated`               | `warn`        | `category`, `original_bytes`, `budget_bytes`, `omitted_bytes`                                                                                                                                                                                                    |
| `lock.acquired`                  | `info`        | `lock_ref`, `lock_id`, `attempt`, `wait_ms`                                                                                                                                                                                                                      |
| `lock.contention`                | `warn`        | `lock_ref`, `holder`, `attempt`, `backoff_ms`, `expired`                                                                                                                                                                                                         |
| `lock.released`                  | `info`        | `lock_ref`, `lock_id`, `hold_ms`, `verified`                                                                                                                                                                                                                     |
| `copilot.invoked`                | `info`        | `model`, `reasoning_effort`, `context_tier`, `timeout_seconds`, `workdir_mode`                                                                                                                                                                                   |
| `copilot.thrashing_detected`     | `warn`        | `tool_name`, `consecutive_failures`, `threshold`, `signature_hash`                                                                                                                                                                                               |
| `github.read`                    | `info`/`warn` | `command` (redacted, bounded), `exit_code`, `duration_ms`                                                                                                                                                                                                        |
| `command.completed`              | `info`/`warn` | `source` (`copilot_tool`, `runner_gate`), `category` (`build`, `test`, `check`), `command`, `command_fingerprint`, `cache_state` (`cold`, `warm`, `unknown`), `host_profile`, `exit_code`, `passed`, `duration_ms`                                               |
| `copilot.completed`              | `info`/`warn` | `model`, `reasoning_effort`, `context_tier` (both settings match `copilot.invoked`: string or `null`), `outcome`, `exit_code`, `duration_ms`, `local_build_ms`, `local_test_ms`, `local_check_ms`, `--usage-output-file`                                         |
| `copilot.usage_unavailable`      | `warn`        | `reason` (`missing_file`, `read_error`, `parse_error`, `empty_usage`), `used_stdout_fallback`, optional redacted `detail`                                                                                                                                        |
| `stage.output_fallback_used`     | `warn`        | `reason` (for example `missing_sentinels`)                                                                                                                                                                                                                       |
| `stage.output_repaired`          | `warn`        | `validation_errors`, `succeeded`                                                                                                                                                                                                                                 |
| `pr.opened`                      | `info`        | `branch`, `base_sha`, `head_sha`, `local_fix_attempts`, `claim_to_pr_ms`                                                                                                                                                                                         |
| `review.submitted`               | `info`        | `verdict` (`approve`, `request_changes`), `blocking_count`, `non_blocking_count`, `model`, `head_sha`, `required_approvals`, `approvals_count`                                                                                                                   |
| `review.dismissal`               | `info`/`warn` | `pr_number`, `head_sha`, `original_reviewer`, `review_id`, `review_sha`, `substitute_reviewer`, `approval_id`, `outcome` (`verified`, `already_superseded`, `stale`, `denied_or_unsupported`, `unknown`), optional `status_code` or redacted `error`             |
| `review.dismissal_note_failed`   | `warn`        | `pr_number`, `head_sha`, `review_id`, redacted `error` when a recovery note could not be posted                                                                                                                                                                  |
| `feedback.thread_resolve_failed` | `warn`        | `thread_id`, `error`                                                                                                                                                                                                                                             |
| `feedback.completed`             | `info`        | `status` (`addressed`, `blocked`), `implemented_count`, `declined_count`, `deferred_count`, `commits_created`, `review_round`                                                                                                                                    |
| `ci.check.completed`             | `info`/`warn` | `workflow_name`, `check_name`, `check_run_id`, `branch_context` (`pr`, `main`), `run_attempt`, `runner_label`, `conclusion`, `duration_ms`                                                                                                                       |
| `ci.failure.classified`          | `info`/`warn` | `check_name`, `classification` (`pr_regression`, `inherited_from_main`, `infra_flake`, `unknown`), `main_status`, `action` (`ci_fix`, `rerun`, `wait`, `escalate`)                                                                                               |
| `ci.run.completed`               | `info`/`warn` | `branch_context` (`pr`, `main`, `main_baseline`), `outcome` (`passed`, `failed`, `cancelled`), `ci_started_at`, `ci_completed_at`, `wait_ms`, `check_count`, `failed_count`, optional `timed_out` and `source`                                                   |
| `retry.checked`                  | `info`        | `counter` (`local_flake_retries`, `local_fix_attempts`, `review_rounds`, `ci_fix_attempts`, `ci_infra_reruns`, `sync_attempts`, `review_failures`), `current`, `limit`, `exceeded`                                                                               |
| `budget.exceeded`                | `warn`        | `scope` (`session`, `issue`), `credits_used`, `credit_limit`                                                                                                                                                                                                     |
| `escalation.triggered`           | `warn`        | `label` (`needs-clarification`, `needs-human`), `reason_code`, `assigned_to`, optional `diagnostic_comment` and `checks` ([Escalation diagnostics](#escalation-diagnostics))                                                                                     |
| `pr.handoff_human_merge`         | `info`        | `matched_paths`, `has_label`, `assigned_to`, `claim_to_handoff_ms`                                                                                                                                                                                               |
| `pr.merged`                      | `info`        | `strategy`, `base_sha`, `head_sha`, `merge_commit_sha`, `branch_deleted`, `claim_to_merge_ms`, `pr_open_to_merge_ms`                                                                                                                                             |
| `issue.completed`                | `info`        | `outcome`, `lead_time_ms`, `triage_to_merge_ms`, `cycle_time_ms`, `end_to_end_ms`, `review_rounds`, `ci_fix_attempts`, `sync_attempts`, [follow-up counts](#stage-7-follow-up-counts), `total_ai_credits`, lifecycle timestamps                                  |
| `followup.failed`                | `error`       | `reason_code`, redacted `detail` for discovery or individual filing failures                                                                                                                                                                                     |
| `backlog.updated`                | `info`        | `action` (`claim`, `outcome`, `release`, `complete`), `affected_issues`                                                                                                                                                                                          |
| `backlog.not_owned`              | `warn`        | `backlog_issue`, `action` (`release`, `outcome`), `issue_number`, `expected_owner`, `current_owner`                                                                                                                                                              |

#### Stage 7 follow-up counts

The parent's `issue.completed` event records `followup_proposals` before any issue writes. With `outcome: completed`, this counts distinct proposals eligible for filing after [open work comparison](./0034-stage7-open-work.md) and deduplication. An empty or fully covered list counts as zero. With `outcome: completed_followup_skipped`, discovery was unavailable, skipped or left unverified work with no eligible proposals, and the count is `null`. The event contains neither proposal text nor discarded ideas.

`followup_issues_filed` counts successful creates only. `followup_issue_numbers` lists those children on the event, never as metric labels. `followup_filing_outcome` distinguishes `not_attempted` (discovery unavailable), `not_needed` (zero proposed), `filed` (all succeeded), `partial` (some succeeded) and `failed` (none succeeded despite proposals). Filing errors keep `outcome: completed` and emit `followup.failed` with `reason_code: followup_issue_create_failed` for each failed write.

These additions are optional in schema version 1. Missing proposal counts and filing outcomes on older events are unknown.

#### Escalation diagnostics

`escalation.triggered` keeps the original timestamp, repository, agent, stage and work correlation. A peer review can have a `pr_number` without an `issue_number` or `issue_trace_id`. Posting on both threads retains both work numbers but emits one event and increments the same counter once.

* `diagnostic_comment` contains `target_kind` (`issue` or `pr`), `target_number` and the positive numeric `comment_id` from the successful GitHub conversation comment POST. For dual posts, prefer the PR diagnostic, falling back to the issue diagnostic when only its ID is available. Never look up the latest comment or repeat a successful write to obtain an ID.
* `checks` lists relevant known `check_kind` (`check_run` or `commit_status`) and `check_id` pairs with optional GitHub Actions `workflow_run_id`. The event's `run_id` still identifies the Fabrica runner.

Both fields are optional in schema version 1. Omit unavailable references. Diagnostic bodies, provider descriptions and URLs are not part of these fields or metric labels.

#### End-to-end issue lifecycle traceability

Because a single GitHub issue traverses multiple stages, independent peer reviewer agents, potential process restarts, and human pauses (`needs-clarification`, `needs-human`, or the Stage 6 reserved-path merge gate), per-process `run_id` and per-stage `copilot_session_id` alone are insufficient to answer *"how long did this issue take end to end from Stage 1 to merged, and where was that time spent?"* ADR 0003 establishes a stateless, GitHub-native correlation contract that works out of the box and feeds the optional software factory telemetry database (Issue #19):

* Deterministic `issue_trace_id`: every runner computes a 128-bit W3C-compatible trace identifier (32 lowercase hex characters) deterministically from the canonical repository and issue identity:

  ```text
  issue_trace_id = hex(SHA-256("fabrica:issue-trace:v1:" + lower(owner/repo) + "#" + issue_number)[0..16])
  ```

  (If the 16-byte slice were ever all zeros, substitute `00000000000000000000000000000001` to satisfy W3C Trace Context.) Because the derivation is deterministic, the authoring agent (Stages 1–3 and 5–7), independent peer reviewer agents (Stage 4), restarted runners, and external collectors all produce the exact same `issue_trace_id` with zero extra GitHub comments or database coordination.
* Lightweight PR body trace anchor and GitHub timeline fallback: when Stage 3 opens a pull request, the runner appends a single-line HTML metadata marker alongside `Closes #<n>` in the PR body:

  ```html
  <!-- fabrica:trace v=1 issue=42 trace_id=4d8f2a1c9b7e3051a6c4e2d8f0193b7a claimed_at=2026-12-10T18:05:12Z -->
  ```

  Stage 4 peers use this anchor (falling back to the linked `Closes #<n>` issue reference) to attach `issue_number` and `issue_trace_id` to every review event, and Stage 6 uses `claimed_at` (cross-checked against the issue's GitHub timeline) to compute elapsed cycle time without requiring an external database. When computing terminal durations on `pr.merged` and `issue.completed`, GitHub's issue and PR timeline remains the authoritative timestamp source whenever available:
  * `issue_created_at`: `issue.createdAt`
  * `triaged_at`: `created_at` of the latest `unlabeled` timeline event for `needs-triage` on the issue (nullable if the issue was never labeled `needs-triage`)
  * `first_claimed_at`: `created_at` of the earliest agent `assigned` timeline event on the issue (falling back to the PR trace anchor's `claimed_at`)
  * `pr_opened_at`: `pr.createdAt`
  * `merged_at`: `pr.mergedAt`
  * `completed_at`: UTC timestamp when Stage 7 finishes follow-up discovery and worktree cleanup
* Standard elapsed-time definitions:
  * `lead_time_ms` (`merged_at - issue_created_at`): total calendar time from issue filing to merge
  * `triage_to_merge_ms` (`merged_at - triaged_at`, nullable): time from human triage completion to merge
  * `cycle_time_ms` (`merged_at - first_claimed_at`): factory execution time from Stage 1 Tier 3 claim to Stage 6 merge
  * `end_to_end_ms` (`completed_at - first_claimed_at`): full agent lifecycle time from Stage 1 claim through Stage 7 completion
  * `claim_to_pr_ms` (`pr_opened_at - first_claimed_at`) and `pr_open_to_merge_ms` (`merged_at - pr_opened_at`): split between implementation/readiness and PR convergence
  * `queue_wait_ms` on `work.claimed`: for Tier 3, elapsed time from `triaged_at` (or `issue_created_at`) to claim; for Tier 2, elapsed time from PR readiness (latest of `needs-review` applied and required CI green when `review.wait_for_ci` is enabled) to peer claim
* Phase decomposition and human-merge reconciliation boundary ([ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md)): while the stateless runner directly emits `issue_trace_id`, milestone timestamps, and aggregate `cycle_time_ms` / `lead_time_ms` on `pr.merged` and `issue.completed`, full wall-clock phase decomposition across all agents—separating pre-claim triage/backlog wait, active agent execution (LLM + local checks), remote CI wait, peer review queue wait, human wait (`needs-clarification`, `needs-human`, `pr.handoff_human_merge`), and rework loops—and post-handoff merge reconciliation for Stage 6 human-merged reserved-path PRs (emitting synthetic `pr.merged_reconciled` and `issue.completed_reconciled` milestones where no runner invokes `gh pr merge`) are performed by the optional software factory telemetry service defined in [ADR 0007](./0007-telemetry-database-state-ledger-and-outbox.md).

#### Build, test, and CI timing telemetry

To separate LLM reasoning latency from local compilation, test execution, and remote CI wait time, the outer runner records build and test durations from two authoritative sources rather than relying on model-estimated timestamps:

* Local build, test, and check commands: as the runner streams Copilot CLI's `--output-format json` stdout events, it tracks shell tool invocation start and completion timestamps (and exit codes) and classifies commands into `build`, `test`, or `check` (lint and repository validation) using built-in toolchain patterns plus optional repository regex overrides under `observability.command_patterns`. Each matched command emits a `command.completed` event containing a redacted, bounded command string, a normalized `command_fingerprint` (grouping equivalent invocations across commits, such as stripping transient flags or paths), `cache_state` (`cold` on the first invocation in a fresh worktree, `warm` on repeat invocations in the same worktree, or `unknown`), and `host_profile` (`os`, `arch`, `cpu_count`, `containerized`), while contributing to per-stage totals (`local_build_ms`, `local_test_ms`, `local_check_ms`) reported on `copilot.completed`.
* Remote CI checks: when polling GitHub check runs in Stage 5 (and optionally when sampling post-merge default-branch workflow runs), the runner records `duration_ms = completedAt - startedAt` (discarding negative or incomplete timestamps) for each completed check run, emitting `ci.check.completed` once per unique `(head_sha, check_run_id, run_attempt)` with `workflow_name`, `branch_context` (`pr` or `main`, where `main` denotes the resolved repository default branch), and `runner_label` (when available) so repeated polling never double-counts a check.

For `ci.run.completed`, `ci_started_at` and `ci_completed_at` are UTC RFC 3339 timestamps with millisecond precision. `wait_ms` measures that interval, not the time until the event was logged. `check_count` and `failed_count` summarize the observed checks. The runner reports `cancelled` when all failing checks were cancelled.

* `pr`: Stage 5b measures terminal PR CI from the earliest start to the latest completion among the latest checks, using the watch interval when timestamps are unavailable. Reruns use only the targeted checks and ignore timestamps before the rerun watch. If the watch times out, Stage 5b reports the positive watch interval with `timed_out: true` and `outcome: "failed"`; terminal runs omit `timed_out`. Stage 1 Tier 2 can also report valid completed check intervals for the verified PR head with `source: "tier2_review_claim"`.
* `main`: A full CI run on the resolved default branch.
* `main_baseline`: Stage 5b reports separate polling waits for default-branch failure attribution and recovery of inherited checks. Each event retains the PR's `head_sha` and includes `timed_out`. Recovery reports `outcome: "passed"` and `timed_out: false`. Expiration of the polling timeout or empty-result grace period sets `timed_out: true` and `outcome: "failed"`, not a separate outcome.

`decompose_issue_timeline` counts `main_baseline` waits and timed-out PR watches toward `remote_ci_wait_ms`. They are not full CI runs, so the rolling `execution_baselines` projection excludes them, unrecognized explicit contexts, and duplicate observations from `tier2_review_claim`. Only `pr` and `main` are accepted explicit contexts for `source=ci_run`; legacy events without `branch_context` retain branch inference.

#### Software factory telemetry database and outcome verification

Structured runner telemetry is designed not only for incident debugging, but also for ingestion into an optional **software factory database** that lets the factory empirically evaluate whether changes delivered their claimed operational effects and catch unintended regressions over time.

Consider a pull request claiming to reduce build time by 30%. Without longitudinal, normalized telemetry, neither a reviewer nor the factory can tell whether a faster single PR run came from a real optimization, a warm cache, or a less-loaded runner, nor whether the speedup actually persisted after merge. To support closed-loop verification without turning a database into a mandatory runtime dependency (preserving [ADR 0001](./0001-monorepo-structure.md)), ADR 0003 establishes three ingestion guarantees:

* Idempotent, versioned ingestion contract: every NDJSON event and `jsonl` metrics record carries `telemetry_schema_version: 1` and a unique `event_id` so external ingestion pipelines (targeting SQLite, DuckDB, PostgreSQL, ClickHouse, or Parquet/lakehouse tables) can ingest runner logs and `jsonl` sinks safely with at-least-once delivery and zero duplicate rows.
* Commit-lineage and environment comparability keys: carrying `repo`, `issue_number`, `pr_number`, `base_sha`, `head_sha`, and `merge_commit_sha` alongside `command_fingerprint`, `cache_state`, `host_profile`, `workflow_name`, `check_name`, `branch_context`, and `runner_label` lets queries compare apples to apples across identical workloads and runner environments.
* Pre-merge and post-merge outcome verification model:
  * Pre-merge signal: a factory query compares PR `head_sha` build, test, and CI timings against the rolling default-branch baseline (`branch_context: "main"`) prior to `base_sha` for matching `command_fingerprint` or `check_name`, `cache_state`, and `host_profile` / `runner_label`, giving Stage 4 reviewers and humans empirical evidence before merge.
  * Post-merge verification: after `pr.merged` records `merge_commit_sha`, the database aggregates subsequent default-branch CI runs (`branch_context: "main"`) and downstream agents' local worktree builds whose `base_sha` descends from `merge_commit_sha` across an observation window (for example, N runs or M days) using robust statistics (median and p90) to judge whether the claimed delta (such as a 30% build-time reduction) actually held in practice.
  * Backlog feedback loop: when post-merge measurements show that a purported optimization missed its target or introduced an unintended regression in build duration, CI wait time, test pass rate, or token and credit consumption, an automated evaluator or operator can file a `needs-triage` follow-up issue linking the original issue, PR, and before-and-after measurements.

The database storage engine, ingestion collector, structured claim-declaration format on issues/PRs, and automated post-merge evaluation jobs remain decoupled from the outer runner and are deferred to a dedicated follow-up ADR.

#### Diagnostic log retention on failure

When a stage exits with `success`, the runner deletes its ephemeral directory (including `copilot-logs/`, `prompt.md`, and `GH_CONFIG_DIR`) immediately. When a stage exits with any non-`success` outcome (`schema_error`, `timeout`, `tool_thrashing`, `contract_violation`, `transient_error`, or `fatal_config_error`), the runner still deletes `GH_CONFIG_DIR` and revokes any minted read-only token unconditionally, but preserves the redacted `copilot-logs/` directory under `observability.failed_log_dir` (defaulting to a runner-managed local directory, keyed by `copilot_session_id` with bounded retention) so operators can diagnose CLI or model failures after the fact.

#### Credential redaction guarantees

The runner applies four defense-in-depth layers to prevent `GH_TOKEN`, Copilot credentials, or provider API keys from ever leaking into logs, GitHub comments, or untrusted subprocesses:

1. Subprocess environment and credential isolation: `GH_TOKEN`, `GITHUB_TOKEN`, `GH_ENTERPRISE_TOKEN`, `COPILOT_ALLOW_ALL`, `GIT_ASKPASS`, `SSH_ASKPASS`, and `SSH_AUTH_SOCK` are scrubbed before spawning `copilot`; `GH_CONFIG_DIR` is redirected to a per-invocation directory; Git credential helpers are disabled via `GIT_CONFIG_*`; `COPILOT_HOME/settings.json` sets `sandbox.auth.gh: false` and `sandbox.auth.git: false`; `COPILOT_GITHUB_TOKEN` and provider secrets are omitted when spawning `gh`; and `--secret-env-vars` hides Copilot/provider secrets from Copilot's child shells and JSON output.
2. Startup secret registry: at initialization, the runner registers the exact values (and URL-encoded and base64-encoded forms when length >= 8) of `GH_TOKEN`, `GITHUB_TOKEN`, `COPILOT_GITHUB_TOKEN`, `COPILOT_PROVIDER_API_KEY`, `COPILOT_PROVIDER_BEARER_TOKEN`, `OTEL_EXPORTER_OTLP_HEADERS` values, `FABRICA_GITHUB_READ_TOKEN`, each minted read-only App token, and any user-declared `observability.extra_secret_env_vars` into a central redactor.
3. Pattern-based scrubbing: serialized logs, errors, and outbound GitHub comments and reviews pass through the redactor before leaving the runner. Registered values and known credential patterns (`ghp_`, `gho_`, `ghu_`, `ghs_`, `ghr_`, `github_pat_` tokens; `Authorization: Bearer ...` and `Basic ...` headers; embedded `x-access-token:` URL credentials; PEM private key blocks) are replaced with `[REDACTED]`.
4. Process-table hygiene: tokens are never placed in CLI arguments or Git remote URLs; `gh` and Git credential helpers read tokens strictly from environment variables or stdin.

#### Optional metrics and OpenTelemetry hooks

Observability works out of the box with zero external services via NDJSON logs and `--usage-output-file`. Teams operating larger agent pools can opt into OpenTelemetry or file-based metrics through `.fabrica/config.yml` or standard OTel environment variables:

* Copilot CLI OpenTelemetry correlation: Copilot CLI natively exports GenAI Semantic Convention traces and metrics when `COPILOT_OTEL_ENABLED=true`, `OTEL_EXPORTER_OTLP_ENDPOINT`, or `COPILOT_OTEL_FILE_EXPORTER_PATH` is set. When OTel is enabled, the runner appends correlation attributes (`fabrica.agent`, `fabrica.repo`, `fabrica.run_id`, `fabrica.workflow` when set, `fabrica.stage`, `fabrica.issue`, `fabrica.issue_trace_id`, `fabrica.pr`) to `OTEL_RESOURCE_ATTRIBUTES` and propagates a W3C `TRACEPARENT` (`00-<issue_trace_id>-<stage_span_id>-01`) into `copilot` so author stages, peer reviews, retries, and nested LLM spans assemble into a single distributed trace waterfall per GitHub issue.
* Pluggable runner metrics sink: the runner defines a thin metrics interface supporting three modes under `observability.metrics_sink`: `none` (default), `jsonl` (appends metric records to a configured local file), and `otlp` (exports via OTLP HTTP when an endpoint is configured).
* Standard runner metric names:
  * `fabrica.issue.lead_time_ms` (histogram, labels: `repo`, `outcome`)
  * `fabrica.issue.cycle_time_ms` (histogram, labels: `repo`, `outcome`)
  * `fabrica.review.queue_wait_ms` (histogram, labels: `repo`)
  * `fabrica.stage.duration_ms` (histogram, labels: `repo`, `stage`, `outcome`)
  * `fabrica.command.duration_ms` (histogram, labels: `repo`, `stage`, `category`, `outcome`)
  * `fabrica.ci.check.duration_ms` (histogram, labels: `repo`, `check_name`, `conclusion`)
  * `fabrica.ci.wait_ms` (histogram, labels: `repo`, `outcome`)
  * `fabrica.lock.wait_ms` and `fabrica.lock.hold_ms` (histograms, labels: `repo`, `lock_ref`)
  * `fabrica.copilot.tokens` (counter, labels: `repo`, `agent`, `stage`, `model`, `token_type`, and `context_tier` when configured)
  * `fabrica.copilot.credits` (counter, labels: `repo`, `agent`, `stage`, `model`, and `context_tier` when configured)
  * `fabrica.review.findings.count` (counter, labels: `repo`, `model`, `severity`, `verdict`)
  * `fabrica.feedback.dispositions.count` (counter, labels: `repo`, `action`)
  * `fabrica.escalation.count` (counter, labels: `repo`, `stage`, `label`, `reason_code`)
  * `fabrica.pr.merged.count` (counter, labels: `repo`, `strategy`)

To bound counter cardinality, only `default` and `long_context` are valid `context_tier` labels. Use `copilot.completed` or the issue timeline breakdown to compare `reasoning_effort`; neither counter includes that label.

#### Additions to `.fabrica/config.yml` (`version: 1`)

All fields introduced by this ADR are optional extensions to the `version: 1` `.fabrica/config.yml` schema from [ADR 0002](./0002-issue-agent-lifecycle.md) with built-in defaults:

```yaml
# Optional extensions to .fabrica/config.yml (version: 1)
reasoning_effort:
  default: null             # none | minimal | low | medium | high | xhigh | max
  readiness: null
  implementation: null
  review: null
  feedback: null
  ci_fix: null
  conflict_resolution: null
  followup: null

context_tier:
  default: null             # default | long_context
  readiness: null
  implementation: null
  review: null
  feedback: null
  ci_fix: null
  conflict_resolution: null
  followup: null

copilot:
  max_ai_credits: null                      # Optional per-session soft credit cap (--max-ai-credits)
  sandbox: true                             # Default unattended posture; set false only inside network-restricted containers
  max_consecutive_identical_tool_failures: 5 # Early-terminate stage on repeated identical failing tool calls

limits:
  max_review_failures: 3    # Maximum Stage 4 peer review failures per PR head SHA before escalation
  max_credits_per_issue: null # Optional cumulative AI credit ceiling across stages for a single issue/PR

prompts:
  dir: .fabrica/prompts
  budgets:
    issue_body_bytes: 32768
    comments_bytes: 49152
    adrs_bytes: 32768
    scoped_guides_bytes: 32768
    pr_diff_bytes: 65536
    ci_logs_bytes: 49152
    total_prompt_bytes: 196608

timeouts:
  readiness_seconds: 300
  implementation_seconds: 1800
  review_seconds: 1800
  feedback_seconds: 1800
  ci_fix_seconds: 900
  conflict_resolution_seconds: 600
  followup_seconds: 300

observability:
  log_format: json          # json | pretty
  log_level: info           # debug | info | warn | error
  copilot_log_level: error  # none | error | warning | info | debug
  failed_log_dir: null      # Directory to retain redacted copilot-logs/ on non-success exits
  metrics_sink: none        # none | jsonl | otlp
  metrics_file: null        # Required when metrics_sink is jsonl
  extra_secret_env_vars: [] # Additional env var names to redact and pass to --secret-env-vars
  command_patterns:         # Optional regex overrides for classifying local build/test/check commands
    build: []
    test: []
    check: []
```

## Alternatives considered

### Using unrestricted built-in GitHub MCP tools inside stages

Leaving Copilot CLI's built-in `github-mcp-server` enabled would let Copilot fetch issues, read PR diffs, and submit reviews directly. We rejected unrestricted access because it couples GitHub operations to the Copilot subscription identity, adds broad tool-schema overhead, and bypasses runner validation before mutations. Running `gh` with a separate read-only credential preserves dynamic discovery without granting write authority. This is consistent with [ADR 0001](./0001-monorepo-structure.md), which rejected GitHub MCP because it couples repository identity to the Copilot session and inflates tool schemas.

### Supplying all GitHub context before launching a stage

Disabling all GitHub tools and relying solely on injected prompt variables keeps subprocess integration smaller. We rejected this restriction because implementation can reveal related issues or changed assumptions that were not apparent at stage start. On-demand read-only `gh` access lets stages investigate that evolving context while leaving all GitHub mutations under runner control. This remains the fallback behavior when no read credential is configured.

### Runner-mediated read-only GitHub MCP server

A runner-managed MCP server could execute an allowlist of typed reads through runner-owned `gh` subprocesses, so Copilot never holds any GitHub credential. It would also let the runner frame, cap, and redact every response. We rejected this option because it requires an inter-process channel between the Copilot-spawned MCP process and the runner, isolated MCP configuration loading, and a runner-maintained operation allowlist and repository filter. It also spends the agent token's API rate limit. A read-only credential enforces the same no-write boundary server-side at GitHub with far less runner code, at the cost of exposing a read-only credential to model-invoked commands and losing runner-side response framing and caps.

### Relying on provider-specific JSON-mode APIs or custom MCP output tools

Forcing structured output via provider-specific response-format flags or registering a dedicated local MCP tool (`submit_stage_result`) would avoid parsing assistant message text. We rejected provider-specific JSON modes because Copilot CLI routes across multiple model families and runs multi-turn tool loops before emitting a final response. We rejected a custom MCP output server for `version: 1` because it adds lifecycle complexity and cross-process transport plumbing inside every stage invocation, whereas sentinel-delimited fenced JSON in `--output-format json` plus a single non-mutating repair pass works uniformly across all models with minimal moving parts.

### Full template engines for prompt overrides

Supporting a full templating engine (such as Handlebars, Jinja2, or Go templates) in `.fabrica/prompts/` would allow repository authors to write conditional branches and loops directly inside prompt files. We rejected full template engines because they couple repository prompt overrides to a specific runner implementation language (before ADR #3 chooses the runtime stack) and expand the attack surface for template injection when rendering untrusted GitHub content.

### Keeping `GH_TOKEN` in the `copilot` child environment

Relying solely on `--deny-tool='shell(gh:*)'` while leaving `GH_TOKEN` set in the subprocess environment would simplify subprocess spawning. We rejected this option because `copilot` itself reads `GH_TOKEN` ahead of stored `/login` credentials (breaking decoupled authentication) and any non-`gh` shell tool (such as `curl`, `python`, or `node`) could still read `GH_TOKEN` from the process environment. Scrubbing `GH_TOKEN` and `GITHUB_TOKEN` before spawning `copilot` enforces isolation at the OS process boundary.

### Tracking `ci_fix_attempts` and `sync_attempts` via PR labels or Git refs

Encoding attempt counts in labels (`fabrica:ci-fix-1`, `fabrica:ci-fix-2`) or dedicated Git refs (`refs/fabrica/attempts/pr-<n>`) avoids parsing PR comments. We rejected labels because they pollute the repository label taxonomy and do not bind attempts to specific head SHAs for idempotent deduplication. We rejected Git refs because they require extra Git ref cleanup on PR close and hide retry history from human reviewers reading the PR conversation.

### Mandating an OpenTelemetry collector from day one

Requiring an OTLP collector for observability would provide uniform dashboards across multi-agent deployments immediately. We rejected making OTel mandatory because it raises the adoption barrier for small teams and local devcontainer workflows. NDJSON logs on `stderr` paired with `--usage-output-file` provide complete observability locally, while OTel attribute propagation and optional OTLP sinks support enterprise monitoring when configured.

### Relying on model-reported build and test durations

Asking Copilot to self-report build and test timings inside stage JSON output (`tests_run`) would avoid inspecting `--output-format json` tool events. We rejected model-reported timings as the telemetry source because language models cannot accurately measure elapsed wall-clock time across shell invocations and often omit failed or intermediate build attempts. Runner-measured tool events and GitHub check-run timestamps provide deterministic, tamper-resistant durations.

### Storing random issue trace IDs in GitHub issue comments

Generating a random UUID at Stage 1 claim time and posting it as an HTML marker comment on the GitHub issue would let agents discover a shared trace ID without a database. We rejected posting extra trace comments on issues because it adds conversation noise, introduces a crash/race window if two agents attempt to initialize a trace comment, and fails to correlate pre-claim events or Stage 4 peer reviews if a comment is missing. Deriving a deterministic 128-bit W3C `issue_trace_id` from `(repo, issue_number)` paired with a lightweight trace anchor in the Stage 3 PR body gives every agent and collector identical correlation with zero extra GitHub writes.

### Embedding a shared telemetry database directly in the outer runner

Bundling a database client and schema migrations directly into the outer runner would let agents query historical metrics immediately without a separate ingestion step. We rejected coupling the runner to a specific database engine in ADR 0003 because [ADR 0001](./0001-monorepo-structure.md) keeps core agent workers stateless and free of mandatory external services, and teams vary widely in preferred analytical backends (SQLite, DuckDB, PostgreSQL, ClickHouse, or warehouse tables). Emitting versioned, idempotent NDJSON and `jsonl` telemetry with commit-lineage and environment comparability keys keeps the runner lightweight while making downstream database ingestion straightforward.

## Consequences

### Positive

* Downstream repositories can tailor stage prompts via `.fabrica/prompts/*.append.md` on `origin/<default>` without risking template injection, broken JSON output parsing, or PR-branch prompt tampering.
* Isolating `GH_CONFIG_DIR`, disabling Git credential helpers and SSH agent forwarding, scrubbing `GH_TOKEN`/`GITHUB_TOKEN`/`COPILOT_ALLOW_ALL`, running in untrusted folders by default (with `--no-custom-instructions` on Stage 4), and disabling built-in MCPs enforce [ADR 0001](./0001-monorepo-structure.md) identity boundaries and [ADR 0002](./0002-issue-agent-lifecycle.md) runner ownership at the OS and CLI levels.
* Direct `gh` access with a separate read-only credential lets stages discover related issues and inspect live context as implementation evolves. GitHub enforces the no-write boundary server-side, and the agent's repository `GH_TOKEN` never reaches Copilot.
* Versioned per-stage JSON contracts paired with independent Git post-condition checks, explicit verdict-to-action mappings, `commit_id`-pinned review submission, and bounded Stage 4 failure limits prevent hallucinated completion claims, stale or contradictory code reviews, and infinite peer-pool retry loops.
* Canonical `fabrica:attempt` PR comments paired with `needs-human` label-removal timeline resets make retry counters crash-safe, spoof-resistant, deduplicated by exact commit SHA, and effortless for humans to reset without memorizing HTML comment syntax.
* Structured, idempotent NDJSON logging with deterministic per-issue `issue_trace_id` correlation, end-to-end lifecycle milestones (`pr.opened`, `pr.handoff_human_merge`, `pr.merged`, `issue.completed`) and lead-time/cycle-time metrics, commit-lineage and environment comparability keys, `--usage-output-file` token/credit tracking, failure log retention, runner-measured local build/test and remote CI timing telemetry, four-layer credential redaction, and optional OTel trace/attribute propagation give operators transparent end-to-end issue duration, cost, and latency visibility today while enabling an optional software factory database to decompose wait times and verify whether merged changes actually achieved claimed improvements (such as build-time reductions).

### Trade-offs and follow-up work

* Relying on sentinel-delimited JSON inside assistant responses requires maintaining strict schema validation and a bounded repair pass, and future Copilot CLI releases with native structured-output flags may allow simplifying extraction in a `schema_version: 2` revision.
* Reading `.fabrica/prompts/` and `scoped_guides` exclusively from `origin/<default>` (while passing `--no-custom-instructions` in Stage 4) prevents PR-branch instruction tampering while keeping subdirectory `AGENTS.md` and `.github/instructions/` rules visible to peer reviewers; however, a pull request that edits a prompt override or `AGENTS.md` cannot test its own modified Stage 4 review prompt on itself until merged (contributors can validate prompt changes locally via unit tests and dry-run prompt rendering in Issue #10).
* Keeping Stage 4 strictly read-only prevents peer reviewers from running local build or test scripts; reviewers rely on runner-verified pre-push local checks and GitHub Actions CI checks (inspectable via read-only `gh`) for execution verification while focusing on static code review.
* Defaulting `copilot.sandbox` to `true` improves unattended safety on supported hosts, but teams deploying in containers or OS environments without `--sandbox` support must explicitly configure `copilot.sandbox: false` alongside container-level filesystem and network egress isolation.
* Live GitHub reads require adopting repositories to register a read-only GitHub App (or issue a fine-grained token) in addition to per-agent `GH_TOKEN` identities. Without one, stages fall back to injected prompt context only.
* Model-invoked commands can read the read-only credential, and `gh` output reaches the model without runner-side XML framing or byte caps, relying on prompt instructions and Copilot CLI's own large-output handling instead.
* Classifying local build, test, and check commands from shell tool invocations relies on pattern matching and `command_fingerprint` normalization; repositories with bespoke build or test wrapper scripts may need to configure `observability.command_patterns` in `.fabrica/config.yml` for accurate categorization and longitudinal comparison.
* When Stage 6 stops at the human reserved-path merge gate (`pr.handoff_human_merge`), no runner executes `gh pr merge`, so `pr.merged` and `issue.completed` are not emitted by a worker; closing out the issue's end-to-end duration for human-merged PRs and computing full active-vs-wait phase breakdowns rely on ingesting GitHub timeline/merge events in the optional telemetry database (Issue #19).
* Copilot CLI flags referenced here (`--output-format json`, `--usage-output-file`, `--disable-builtin-mcps`, `--add-dir`, `--no-custom-instructions`, `--allow-tool`, `--deny-tool`, `--secret-env-vars`, `--sync-session`, `--sandbox`) require pinning or checking a compatible minimum Copilot CLI version in the devcontainer and runner startup health check.

## Follow-up decisions

Subsequent ADRs and implementation stories will settle the remaining adjacent boundaries:

* Backlog Issue markdown schema, parser tolerance rules, and `refs/fabrica/locks/backlog` lock-lease edge cases (established in [ADR 0004](./0004-backlog-schema-parser-and-lock-protocol.md))
* Outer runner implementation language, packaging format, minimum `copilot` CLI version check, read-only GitHub App registration, and downstream repository adoption model (established in [ADR 0005](./0005-outer-runner-runtime-packaging-and-adoption.md))
* Concrete prompt template files, JSON Schema validators, read-only credential minting and `GH_CONFIG_DIR` provisioning, attempt marker parser, and redacting logger implementation (tracked in Issue #10)
* Deterministic test-validity verification for bug fixes and new tests (tracked in Issue #17)
* Automated issue decomposition stage for oversized backlog items (tracked in Issue #18)
* Software factory telemetry database architecture, central state ledger, outbox-first GitHub writes, and analytical queries (tracked in Issue #19)
* Optional pre-implementation design critique phase and multi-model decision council (tracked in Issue #20)
* Pluggable verification gates and multimodal UI/visual review support (tracked in Issue #21)
* Post-merge outcome verification, structured claim declarations, production telemetry ingestion, and soak evaluation (tracked in Issue #22)
