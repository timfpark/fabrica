---
title: "ADR 0003: Stage Prompt Templates, Runner-Copilot Output Contracts, and Observability"
description: Defines stage prompt template architecture and overrides, non-interactive Copilot CLI invocation contracts, structured per-stage JSON output schemas, GitHub PR attempt marker comments, and structured logging with credential redaction
author: Tim Park
ms.date: 2026-12-09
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
estimated_reading_time: 14
---

## Decision summary

* Status: Accepted (2026-12-09)
* Subsystems: `agent`
* Built-in stage prompts use plain Markdown templates with single-pass `{{variable}}` interpolation, deterministic context-injection byte budgets, explicit untrusted-data XML boundary tags, and repository-level overrides loaded exclusively from `origin/main` under `.fabrica/prompts/` (supporting append mode by default and replace mode while preserving an immutable runner safety and output envelope).
* The outer runner invokes GitHub Copilot CLI (`copilot`) non-interactively with `--output-format json`, `--no-ask-user`, `--no-auto-update`, `--trust-folder`, `--disable-builtin-mcps`, `--sync-session=off`, `--session-id`, and `--usage-output-file`, while scrubbing `GH_TOKEN` and `GITHUB_TOKEN` from the child environment and enforcing stage-scoped working directory and `--deny-tool` boundaries so the outer runner exclusively owns Git pushes and GitHub mutations.
* Every Copilot CLI stage returns a machine-readable JSON object wrapped in `<!-- fabrica:output:start -->` and `<!-- fabrica:output:end -->` delimiters conforming to a versioned per-stage schema (`schema_version: 1`) paired with runner-side Git invariants, one bounded non-mutating repair pass on malformed output, and deterministic fallback or escalation rules.
* GitHub PR retry counters (`ci_fix_attempts` and `sync_attempts`) are encoded in canonical single-line `<!-- fabrica:attempt v=1 ... -->` PR conversation comments, parsed with code-fence stripping, author filtering, `(type, head)` deduplication, and explicit human reset support (`<!-- fabrica:reset v=1 ... -->`).
* The outer runner emits NDJSON structured logs to `stderr` covering stage transitions, lock latency, Copilot usage from `--usage-output-file`, retry checks, and escalation reasons, enforces four-layer credential redaction across logs and GitHub comments, and exposes optional OpenTelemetry attribute propagation and pluggable metrics sinks without requiring an external collector.

## Context

[ADR 0002](./0002-issue-agent-lifecycle.md) separates deterministic outer runner orchestration from language-model reasoning by invoking fresh, stage-scoped GitHub Copilot CLI (`copilot`) sessions for Stages 2, 3, 4, 5a, 5b, 5c, and 7 while deriving retry budgets from GitHub PR state.

Before implementing the outer runner or selecting its runtime stack, five interface contracts between the runner, Copilot CLI, adopting repositories, and operators must be settled:

* Prompt rendering and repository customization rules must let adopting teams inject domain standards without opening template-injection vectors, exceeding prompt or argument budgets, or letting an untrusted pull request alter its own review prompt.
* Subprocess invocation rules must account for actual `copilot` CLI behavior, including the fact that `copilot` reads `GH_TOKEN` and `GITHUB_TOKEN` ahead of stored `/login` credentials and ships built-in MCP servers (`github-mcp-server`, `githubiq`) unless explicitly disabled.
* Machine-readable output schemas must give the deterministic runner exact verdicts, structured findings, and git cross-check invariants so malformed model prose never corrupts GitHub state or triggers silent merges.
* Attempt marker comments on pull requests need a canonical grammar and parsing specification so restarted agents compute identical `ci_fix_attempts` and `sync_attempts` counts without double-counting or being spoofed by quoted text.
* Operational telemetry needs structured logs, token and credit accounting, and defense-in-depth secret redaction that never leaks `GH_TOKEN` or Copilot credentials into logs, process tables, or GitHub comments.

## Decisions

### 1. Prompt template architecture, budgets, and overrides

#### Canonical stage identifiers and template syntax

Fabrica defines seven built-in stage prompt templates mapped 1:1 to the `models` keys in `.fabrica/config.yml` from [ADR 0002](./0002-issue-agent-lifecycle.md):

| Stage | Canonical key         | Lifecycle phase                    | Workspace mode |
|-------|-----------------------|------------------------------------|----------------|
| 2     | `readiness`           | Assess readiness                   | Read-only      |
| 3     | `implementation`      | Implement and open PR              | Read-write     |
| 4     | `review`              | Peer code review                   | Read-only      |
| 5a    | `feedback`            | Assess and address review feedback | Read-write     |
| 5b    | `ci_fix`              | Diagnose and repair CI failures    | Read-write     |
| 5c    | `conflict_resolution` | Resolve `main` merge conflicts     | Read-write     |
| 7     | `followup`            | Follow-up discovery after merge    | Read-only      |

Each template is a UTF-8 Markdown file with optional YAML frontmatter (`stage`, `schema_version`, `description`) and single-pass `{{variable_name}}` placeholder interpolation:

* Placeholder names match `^[a-z][a-z0-9_]*$`. Control flow directives (conditionals, loops, filters, or embedded expressions) are prohibited so templates stay runtime-independent across languages and immune to template-engine code execution.
* Substitution executes in a single pass. Text inserted from GitHub issues, comments, diffs, or CI logs is never re-scanned for `{{...}}` sequences.
* Any unknown or unresolved `{{...}}` placeholder in a built-in or override template causes template validation to fail fast before launching `copilot`.

#### Untrusted content framing

GitHub issues, comments, pull request descriptions, diffs, and CI logs may contain untrusted text or adversarial instructions. Before interpolating any GitHub-sourced variable, the runner wraps the value in deterministic XML boundary tags such as `<untrusted_issue_body>...</untrusted_issue_body>`, `<untrusted_issue_comments>...</untrusted_issue_comments>`, `<untrusted_pr_diff>...</untrusted_pr_diff>`, `<untrusted_review_threads>...</untrusted_review_threads>`, and `<untrusted_ci_logs>...</untrusted_ci_logs>`. Any literal closing tag sequence inside the payload is escaped prior to injection, and an immutable runner preamble instructs Copilot to treat all `<untrusted_*>` blocks strictly as data to inspect rather than instructions to follow.

#### Standard variable catalog

All templates share a base variable set, and stage templates receive additional context specific to their phase:

| Scope                 | Variables                                                                                                                    |
|-----------------------|------------------------------------------------------------------------------------------------------------------------------|
| Common                | `repo`, `stage`, `issue_number`, `issue_title`, `issue_body`, `issue_comments`, `adr_index`, `relevant_adrs`, `agents_guide` |
| `review`              | `pr_number`, `pr_title`, `pr_body`, `pr_diff`, `base_branch`, `head_branch`, `head_sha`                                      |
| `feedback`            | `pr_number`, `pr_title`, `pr_body`, `review_threads`, `head_branch`, `head_sha`, `review_round`, `max_review_rounds`         |
| `ci_fix`              | `pr_number`, `head_branch`, `head_sha`, `failed_checks`, `failed_ci_logs`, `attempt_number`, `max_attempts`                  |
| `conflict_resolution` | `pr_number`, `base_branch`, `head_branch`, `head_sha`, `conflict_files`, `attempt_number`, `max_attempts`                    |
| `followup`            | `pr_number`, `pr_title`, `pr_diff`, `review_threads`, `merge_commit_sha`                                                     |

#### Context-injection budgets and deterministic truncation

To prevent oversized payloads from exhausting model context windows or inflating token cost, the runner enforces deterministic UTF-8 byte budgets per context category before assembling the final prompt. Every truncation inserts an explicit `[truncated: <n> bytes omitted]` marker and records a `prompt.truncated` log event.

| Artifact category | Config key           | Default budget | Truncation policy                                                                                  |
|-------------------|----------------------|----------------|----------------------------------------------------------------------------------------------------|
| Issue body        | `issue_body_bytes`   | `32768`        | Head-preserving; retains specification and acceptance criteria from the start of the body          |
| Comments/threads  | `comments_bytes`     | `49152`        | Prioritizes unresolved threads and newest comments; drops oldest resolved chatter first            |
| ADR context       | `adrs_bytes`         | `32768`        | Always includes `docs/adrs/README.md` plus `Decision summary` sections of subsystem-matched ADRs   |
| PR diff           | `pr_diff_bytes`      | `65536`        | Strips binary and lockfile noise first; appends `git diff --stat` and file list when truncated     |
| Failed CI logs    | `ci_logs_bytes`      | `49152`        | Tail-preserving per failing job so final errors, assertions, and stack traces survive              |
| Total prompt cap  | `total_prompt_bytes` | `196608`       | Hard ceiling across the assembled prompt; trims lowest-priority artifacts proportionally if needed |

When `pr_diff` or `relevant_adrs` is truncated, the prompt informs Copilot that full files and Git history remain directly inspectable inside its local working directory.

#### Downstream repository overrides

Adopting repositories customize stage prompts via `.fabrica/prompts/` (or the path configured in `prompts.dir` in `.fabrica/config.yml`). To prevent untrusted pull requests from modifying their own review or implementation criteria, the runner always reads `.fabrica/prompts/` from `origin/main` alongside `.fabrica/config.yml`, never from a feature branch or PR head checkout.

Assembly follows strict precedence across two override modes:

1. Base body: `.fabrica/prompts/<stage>.md` (replace mode) if present on `origin/main`, otherwise the runner's built-in template for `<stage>`.
2. Shared appendix: `.fabrica/prompts/common.append.md` if present on `origin/main`.
3. Stage appendix: `.fabrica/prompts/<stage>.append.md` if present on `origin/main` (append mode, recommended default for repository checklists and coding standards).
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
  --trust-folder \
  --disable-builtin-mcps \
  --sync-session=off \
  --session-id <runner_generated_uuid> \
  --usage-output-file <ephemeral_dir>/usage.json \
  --log-dir <ephemeral_dir>/copilot-logs \
  --log-level <configured_copilot_log_level> \
  --secret-env-vars=<comma_separated_secret_var_names> \
  [stage permission flags] \
  [optional --reasoning-effort <level>] \
  [optional --max-ai-credits <credits>] \
  -p <prompt_directive>
```

Key behavioral guarantees of these flags:

* Structured event capture (`--output-format json --stream off --no-color`) emits JSONL objects to stdout so the runner extracts the final assistant message and tool error telemetry without scraping terminal formatting.
* Headless determinism (`--no-ask-user --no-auto-update --trust-folder --sync-session=off`) prevents interactive prompts, mid-run auto-update downloads, persistent global folder trust pollution across ephemeral worktrees, and background session history sync.
* Tool-surface isolation (`--disable-builtin-mcps`) removes built-in GitHub MCP servers (`github-mcp-server`, `githubiq`), avoiding large MCP tool-schema overhead and preventing Copilot from calling GitHub APIs under the Copilot subscription identity rather than the runner's `GH_TOKEN`.
* Prompt delivery avoids OS `ARG_MAX` limits and keeps issue bodies, comments, and CI logs out of OS process tables (`ps` / `/proc/<pid>/cmdline`). The runner writes the assembled prompt to a mode-`0600` file inside a per-invocation mode-`0700` ephemeral directory and delivers it via piped `stdin` paired with a short static `-p` directive (`Execute the stage instructions provided on stdin.`). If an overflow artifact exceeds the inline prompt budget, the runner places it read-only in that ephemeral directory with `--add-dir <ephemeral_dir>` and `--deny-tool='write(<ephemeral_dir>/**)'`.

#### Credential decoupling in child environments

Copilot CLI checks `COPILOT_GITHUB_TOKEN`, `GH_TOKEN`, and `GITHUB_TOKEN` (in that precedence order) ahead of stored `/login` credentials. Passing the runner's repository `GH_TOKEN` into a `copilot` child process would both override Copilot's decoupled authentication and expose the agent's repository token to model-invoked shell commands.

Therefore, the outer runner enforces strict environment separation on every `copilot` invocation:

* Scrub `GH_TOKEN` and `GITHUB_TOKEN` from the `copilot` subprocess environment before spawning.
* Authenticate Copilot CLI independently via `COPILOT_GITHUB_TOKEN` (when explicitly provided for headless containers) or an isolated `COPILOT_HOME` credential store.
* Pass `--secret-env-vars` naming `COPILOT_GITHUB_TOKEN`, `COPILOT_PROVIDER_API_KEY`, `COPILOT_PROVIDER_BEARER_TOKEN`, and any additional repository-configured secret variable names so Copilot strips them from child shell/MCP environments and masks them in JSON output.
* Conversely, `gh` subprocesses launched by the outer runner receive `GH_TOKEN` and never receive `COPILOT_GITHUB_TOKEN` or `COPILOT_PROVIDER_*` variables.

#### Working directory isolation and permission profiles

Every stage runs in an explicit `-C <workdir>` directory with stage-scoped tool permissions. Because `--deny-tool` rules in Copilot CLI always win over `--allow-all-tools`, the runner blocks remote Git pushes and `gh` CLI mutations across every stage so the outer runner remains the sole actor pushing branches or mutating GitHub state:

| Stage(s)                                                      | Working directory (`-C`)                            | Permission flags                                                                                            | Post-exit Git invariant                             |
|---------------------------------------------------------------|-----------------------------------------------------|-------------------------------------------------------------------------------------------------------------|-----------------------------------------------------|
| `readiness`                                                   | Clean detached worktree at `origin/main`            | `--deny-tool=write --deny-tool='shell(git push)' --deny-tool='shell(git commit)' --deny-tool='shell(gh:*)'` | `git status --porcelain` empty; `HEAD` unchanged    |
| `review`                                                      | Clean detached worktree at exact PR `headRefOid`    | `--deny-tool=write --deny-tool='shell(git push)' --deny-tool='shell(git commit)' --deny-tool='shell(gh:*)'` | `git status --porcelain` empty; `HEAD` unchanged    |
| `followup`                                                    | Clean detached worktree at post-merge `origin/main` | `--deny-tool=write --deny-tool='shell(git push)' --deny-tool='shell(git commit)' --deny-tool='shell(gh:*)'` | `git status --porcelain` empty; `HEAD` unchanged    |
| `implementation`, `feedback`, `ci_fix`, `conflict_resolution` | Dedicated feature worktree (`issue/<n>-<slug>`)     | `--allow-all-tools --deny-tool='shell(git push)' --deny-tool='shell(git remote)' --deny-tool='shell(gh:*)'` | Verified by stage-specific commit/cleanliness check |

Read-only stages rely on Copilot CLI's built-in read-only tool and command auto-approval without granting `--allow-all-tools` or `write`. If a read-only stage modifies tracked or untracked files in its worktree, the runner classifies the run as `contract_violation`, discards the worktree, and escalates rather than trusting the output.

#### Model and reasoning effort precedence

Model resolution follows the strict precedence established in [ADR 0002](./0002-issue-agent-lifecycle.md):

1. `FABRICA_MODEL_<STAGE>` environment variable (uppercase canonical stage key, such as `FABRICA_MODEL_REVIEW` or `FABRICA_MODEL_CONFLICT_RESOLUTION`)
2. `FABRICA_MODEL` environment variable
3. `.fabrica/config.yml` `models.<stage>` (when non-null)
4. `.fabrica/config.yml` `models.default`

Optional reasoning effort resolves identically (`FABRICA_REASONING_EFFORT_<STAGE>` > `FABRICA_REASONING_EFFORT` > `models.reasoning_effort.<stage>` > `models.reasoning_effort.default`) and is passed via `--reasoning-effort` only when non-null.

#### Timeouts, process teardown, and exit-code classification

Each stage enforces a wall-clock timeout configured under `timeouts` in `.fabrica/config.yml`:

| Stage                 | Default timeout (seconds) |
|-----------------------|---------------------------|
| `readiness`           | `300`                     |
| `implementation`      | `1800`                    |
| `review`              | `600`                     |
| `feedback`            | `900`                     |
| `ci_fix`              | `900`                     |
| `conflict_resolution` | `600`                     |
| `followup`            | `300`                     |

The runner launches `copilot` in its own OS process group (POSIX `setsid` / process group leader). When a wall-clock timeout expires, the runner sends `SIGTERM` to the entire process group, waits 15 seconds for clean shutdown and usage file flushing, and sends `SIGKILL` to the process group if any child process survives.

Runner exit handling maps subprocess results into six deterministic outcome classifications:

| Outcome              | Trigger condition                                                                           | Runner action                                                                                                      |
|----------------------|---------------------------------------------------------------------------------------------|--------------------------------------------------------------------------------------------------------------------|
| `success`            | Exit code `0`, valid stage JSON output, and all post-exit Git invariants satisfied          | Advance state machine using parsed output                                                                          |
| `schema_error`       | Exit code `0` but output missing, unparseable, or fails schema/semantic validation          | Run at most 1 non-mutating repair pass; apply stage fallback or escalate if still invalid                          |
| `transient_error`    | Non-zero exit with rate-limit, HTTP `429`/`5xx`, or transient network signature             | Retry with exponential backoff and jitter (up to 3 local retries); does not consume PR retry budgets               |
| `fatal_config_error` | Non-zero exit with authentication failure, unknown model, invalid CLI flag, or policy block | Stop retrying immediately; log fatal error and escalate or halt runner                                             |
| `timeout`            | Wall-clock timeout triggered process-group termination                                      | Retry once for read-only stages (`readiness`, `review`, `followup`); escalate to `needs-human` for mutating stages |
| `contract_violation` | Read-only stage mutated worktree, or mutating stage violated required Git post-conditions   | Discard invalid state and execute Human Escalation (or release review claim in Stage 4)                            |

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
     "verdict": "ready | needs_clarification",
     "questions": [
       {
         "id": "q1",
         "topic": "Short topic label",
         "question": "Concrete question for the issue owner",
         "file_refs": ["docs/adrs/0002-issue-agent-lifecycle.md"],
         "suggested_default": "Optional concrete default if acceptable"
       }
     ],
     "acceptance_criteria_checked": ["Criterion 1", "Criterion 2"],
     "assumptions": ["Non-blocking assumption recorded for traceability"]
   }
   ```

   Semantic invariant: `verdict == "ready"` requires `questions` to be empty; `verdict == "needs_clarification"` requires at least one question.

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

   Semantic and Git invariants: `status == "blocked"` requires a non-empty `blocking_reason`. When `status == "completed"`, the runner independently verifies `git rev-list --count origin/main..HEAD >= 1` and clean working tree (`git status --porcelain` empty); if no commits exist or uncommitted changes remain, the runner overrides to `contract_violation` and escalates to `needs-human`. The runner appends `Closes #<issue_number>` to the PR body deterministically.

3. Stage 4 (`review`):

   ```json
   {
     "schema_version": 1,
     "stage": "review",
     "summary": "Found one blocking bug in lock expiry comparison.",
     "verdict": "approve | request_changes",
     "review_body": "Top-level review summary posted via gh pr review.",
     "findings": [
       {
         "severity": "blocking | non_blocking",
         "path": "src/backlog/lock.ts",
         "line": 84,
         "end_line": 92,
         "comment": "Concrete explanation of the defect and required fix.",
         "suggestion": "Optional code or design remediation"
       }
     ]
   }
   ```

   Semantic invariant: `verdict == "request_changes"` requires at least one finding with `severity == "blocking"`; `verdict == "approve"` requires zero findings with `severity == "blocking"`. Any contradiction fails validation so a review never approves while reporting blocking bugs.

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

   Semantic and Git invariants: when `status == "addressed"`, every unresolved review thread ID supplied to Stage 5a MUST have a corresponding entry in `dispositions`. When `commits_created == true`, the runner verifies at least one new commit exists beyond the prior PR `headRefOid` and the working tree is clean before pushing.

5. Stage 5b (`ci_fix`):

   ```json
   {
     "schema_version": 1,
     "stage": "ci_fix",
     "summary": "Fixed markdownlint table alignment failure in ADR 0003.",
     "status": "fixed | unfixable",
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

   Semantic and Git invariants: `status == "unfixable"` requires a non-empty `blocking_reason` and triggers Human Escalation immediately without wasting remaining `ci_fix_attempts`. When `status == "fixed"`, the runner verifies at least one new commit exists beyond the failing `headRefOid` and the working tree is clean before pushing and posting the `ci_fix` attempt marker.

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
     "tests_run": [
       {
         "command": "./tools/check",
         "passed": true
       }
     ],
     "blocking_reason": null
   }
   ```

   Semantic and Git invariants: when `status == "resolved"`, the runner verifies zero unmerged paths (`git diff --name-only --diff-filter=U` empty), no leftover merge state (`.git/MERGE_HEAD` absent), a clean working tree, and a new head commit containing `origin/main` as an ancestor before pushing and posting the `sync` attempt marker.

7. Stage 7 (`followup`):

   ```json
   {
     "schema_version": 1,
     "stage": "followup",
     "summary": "Identified one deferred follow-up story from review discussion.",
     "proposals": [
       {
         "title": "Add configurable OTLP batch flush interval",
         "rationale": "Deferred during PR review to keep initial harness focused.",
         "subsystems": ["agent", "config"],
         "body_markdown": "## Context\n\n...",
         "source_refs": ["PR #42 review comment on metrics.ts"]
       }
     ]
   }
   ```

   Semantic invariant: `proposals` contains between `0` and `5` items (additional items are rejected by schema validation to prevent backlog noise). The runner appends backlinks to the completed parent issue and merged PR, applies `needs-triage`, and assigns the resolved human owner per [ADR 0002](./0002-issue-agent-lifecycle.md).

#### Validation, repair pass, and terminal fallback rules

The outer runner parses and validates stage outputs in four deterministic steps:

1. Primary extraction: read the final assistant message from `--output-format json` JSONL output, extract the last `<!-- fabrica:output:start --> ... <!-- fabrica:output:end -->` block, strip optional ` ```json ` fences, parse JSON, and validate against the stage schema and cross-check invariants.
2. Narrow fallback extraction: if sentinel markers are absent, check whether the final assistant message contains a trailing fenced ` ```json ` block whose `schema_version` and `stage` match. If valid, accept it and emit a `stage.output_fallback_used` warning log so prompt drift remains visible.
3. Single non-mutating repair pass: if extraction or validation fails, run at most one repair invocation against the same stage model with `write` and `shell` tools denied (`--deny-tool=write --deny-tool=shell`), supplying the malformed assistant response and exact schema validation errors to reformat the output without modifying the worktree.
4. Terminal failure handling if the repair pass also fails:
   * Stages 2, 3, 5a, 5b, and 5c: execute Human Escalation per [ADR 0002](./0002-issue-agent-lifecycle.md) (`needs-human`, diagnostic comment containing redacted validation errors, unassign, clear backlog `Owner` under lock, remove local worktree).
   * Stage 4 (`review`): never submit an unvalidated or partial review. Unassign `@me` from the PR, leave `needs-review` intact, delete the temporary review worktree, and emit an error log so another peer can pick up the review (if a PR accumulates consecutive Stage 4 failures across peers, operators can inspect `escalation` or `copilot.completed` logs).
   * Stage 7 (`followup`): because the PR is already merged and the backlog row is already updated, log an error, post a brief note on the closed issue noting that follow-up discovery output failed validation, skip creating follow-up issues, and proceed unconditionally with worktree and branch cleanup.

### 4. GitHub PR attempt marker comment schema

[ADR 0002](./0002-issue-agent-lifecycle.md) derives `ci_fix_attempts` and `sync_attempts` from PR comments so retry limits remain enforced across restarts and host changes.

#### Canonical marker grammar

Every runner-posted PR status comment for a Stage 5b CI fix or Stage 5c `main` sync embeds a single-line HTML comment on its final line:

```html
<!-- fabrica:attempt v=1 type=ci_fix count=1 head=0123456789abcdef0123456789abcdef01234567 from=fedcba9876543210fedcba9876543210fedcba98 agent=adam at=2026-12-09T18:30:00Z -->
```

Grammar and field definitions:

* Pattern: `^<!-- fabrica:attempt ([a-z][a-z0-9_]*=[A-Za-z0-9._:@/-]+)( [a-z][a-z0-9_]*=[A-Za-z0-9._:@/-]+)* -->$` (anchored on a standalone line with optional leading or trailing horizontal whitespace).
* `v` (required in writer output; defaults to `1` if omitted for backward compatibility with minimal examples): integer schema version (`1`).
* `type` (required): `ci_fix` or `sync`. Parsers ignore unrecognized `type` values so future marker types remain forward-compatible.
* `count` (required): positive base-10 integer (`1`, `2`, ...) recording the 1-based attempt number at posting time for human auditability.
* `head` (required): lowercase hexadecimal Git SHA (7 to 40 characters; writers emit the full 40-character `headRefOid`) of the commit pushed by this attempt.
* `from` (optional; emitted by writers): 40-character lowercase hex SHA of the PR head immediately before the attempt.
* `agent` (optional; emitted by writers): GitHub login of the posting agent.
* `at` (optional; emitted by writers): UTC RFC 3339 timestamp (`YYYY-MM-DDTHH:MM:SSZ`).

Writers emit keys in canonical order (`v`, `type`, `count`, `head`, `from`, `agent`, `at`). Parsers accept keys in any order and ignore unknown keys.

#### Human reset marker

When a human resolves a `needs-human` escalation on a PR and removes `needs-human` so the authoring agent can resume Stage 5, prior attempt markers would otherwise immediately re-trigger the retry limit. A repository collaborator with write, maintain, or admin permission may post a standalone reset marker in a PR conversation comment:

```html
<!-- fabrica:reset v=1 type=ci_fix at=2026-12-09T19:00:00Z -->
```

Valid `type` values for `fabrica:reset` are `ci_fix`, `sync`, and `all`. Only reset markers authored by an account other than `pr.author.login` whose `authorAssociation` is `OWNER`, `MEMBER`, or `COLLABORATOR` are honored, preventing an agent from resetting its own retry budget.

#### Parsing, deduplication, and crash-safety rules

1. Surface filter: scan only top-level PR conversation comments (`gh pr view <pr> --json comments,author`) in chronological `createdAt` order, ignoring inline code-review comments.
2. Code-fence stripping: strip fenced code blocks (triple backticks and tildes) from each comment body before matching markers so quoted documentation or examples cannot manipulate retry counts.
3. Author filter: for `fabrica:attempt`, count only comments where `comment.author.login == pr.author.login`. For `fabrica:reset`, honor only comments meeting the maintainer rule above.
4. Reset windowing: for each counter `T` (`ci_fix` or `sync`), find the latest valid `fabrica:reset` comment with `type=T` or `type=all` and consider only `fabrica:attempt` markers posted strictly after that reset comment.
5. Idempotent deduplication: collect unique `(type, head)` pairs in the active window (normalizing `head` to lowercase and treating a 7+ character prefix match against a 40-character SHA as the same commit). The effective counter value is the number of distinct `head` commits recorded for `type`.
6. Side-effect ordering: in Stages 5b and 5c, the runner pushes the new branch commit before posting the `fabrica:attempt` comment. If the process crashes between push and comment, the next poll observes CI running on the newly pushed head rather than repeating an unpushed fix loop.

### 5. Observability, credential redaction, and metrics hooks

#### Structured NDJSON runner logs

The outer runner writes one JSON object per line (NDJSON) to `stderr` by default (keeping `stdout` clean for future CLI subcommands). A `pretty` human-readable formatter is available for local interactive sessions via `logging.format` or `FABRICA_LOG_FORMAT`, defaulting to `json` whenever `stderr` is not a TTY.

Every log record includes six mandatory base fields plus contextual correlation fields whenever operating on a work item:

```json
{
  "ts": "2026-12-09T18:30:12.410Z",
  "level": "info",
  "event": "copilot.completed",
  "agent": "adam",
  "repo": "timfpark/fabrica",
  "run_id": "8f3b2c4e-9d1a-4b7f-a2c1-5e6d7f8a9b0c",
  "stage": "review",
  "issue_number": 5,
  "pr_number": 16,
  "head_sha": "0123456789abcdef0123456789abcdef01234567",
  "copilot_session_id": "2a9e1f00-3b4c-4d5e-8f90-1a2b3c4d5e6f",
  "model": "claude-opus-5.5",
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

| Event name                   | Level         | Required event-specific fields                                                                  |
|------------------------------|---------------|-------------------------------------------------------------------------------------------------|
| `runner.started`             | `info`        | `version`, `config_source`, `backlog_issue`                                                     |
| `stage.transition`           | `info`        | `from_stage`, `to_stage`, `reason`, `duration_ms`                                               |
| `work.claimed`               | `info`        | `tier` (`1`, `2`, `3`), `target_type` (`issue`, `pr`), `target_number`                          |
| `prompt.rendered`            | `debug`       | `template_source` (`builtin`, `override`), `append_files`, `rendered_bytes`, `truncated`        |
| `prompt.truncated`           | `warn`        | `category`, `original_bytes`, `budget_bytes`, `omitted_bytes`                                   |
| `lock.acquired`              | `info`        | `lock_ref`, `lock_id`, `attempt`, `wait_ms`                                                     |
| `lock.contention`            | `warn`        | `lock_ref`, `holder`, `attempt`, `backoff_ms`, `expired`                                        |
| `lock.released`              | `info`        | `lock_ref`, `lock_id`, `hold_ms`, `verified`                                                    |
| `copilot.invoked`            | `info`        | `model`, `reasoning_effort`, `timeout_seconds`, `workdir_mode`                                  |
| `copilot.completed`          | `info`/`warn` | `model`, `outcome`, `exit_code`, `duration_ms`, usage fields from `--usage-output-file`         |
| `stage.output_fallback_used` | `warn`        | `reason`, `repaired`                                                                            |
| `retry.checked`              | `info`        | `counter` (`review_rounds`, `ci_fix_attempts`, `sync_attempts`), `current`, `limit`, `exceeded` |
| `escalation.triggered`       | `warn`        | `label` (`needs-clarification`, `needs-human`), `reason_code`, `assigned_to`                    |
| `pr.merged`                  | `info`        | `strategy`, `merge_commit_sha`, `branch_deleted`                                                |
| `backlog.updated`            | `info`        | `action` (`claim`, `outcome`, `release`, `complete`), `affected_issues`                         |

#### Credential redaction guarantees

The runner applies four defense-in-depth layers to prevent `GH_TOKEN`, Copilot credentials, or provider API keys from ever leaking into logs, GitHub comments, or untrusted subprocesses:

1. Subprocess environment separation: `GH_TOKEN` and `GITHUB_TOKEN` are scrubbed before spawning `copilot`, `COPILOT_GITHUB_TOKEN` and provider secrets are omitted when spawning `gh`, and `--secret-env-vars` hides Copilot/provider secrets from Copilot's child shells and JSON output.
2. Startup secret registry: at initialization, the runner registers the exact values (and URL-encoded and base64-encoded forms when length >= 8) of `GH_TOKEN`, `GITHUB_TOKEN`, `COPILOT_GITHUB_TOKEN`, `COPILOT_PROVIDER_API_KEY`, `COPILOT_PROVIDER_BEARER_TOKEN`, `OTEL_EXPORTER_OTLP_HEADERS` values, and any user-declared `observability.extra_secret_env_vars` into a central redactor.
3. Pattern-based scrubbing: every serialized log line, error message, and outbound GitHub comment or review body passes through the redactor before leaving the process. Both registered exact values and known credential patterns (`ghp_`, `gho_`, `ghu_`, `ghs_`, `ghr_`, `github_pat_` tokens; `Authorization: Bearer ...` and `Basic ...` headers; embedded `x-access-token:` URL credentials; PEM private key blocks) are replaced with `[REDACTED]`.
4. Process-table hygiene: tokens are never placed in CLI arguments or Git remote URLs; `gh` and Git credential helpers read tokens strictly from environment variables or stdin.

#### Optional metrics and OpenTelemetry hooks

Observability works out of the box with zero external services via NDJSON logs and `--usage-output-file`. Teams operating larger agent pools can opt into OpenTelemetry or file-based metrics through `.fabrica/config.yml` or standard OTel environment variables:

* Copilot CLI OpenTelemetry correlation: Copilot CLI natively exports GenAI Semantic Convention traces and metrics when `COPILOT_OTEL_ENABLED=true`, `OTEL_EXPORTER_OTLP_ENDPOINT`, or `COPILOT_OTEL_FILE_EXPORTER_PATH` is set. When OTel is enabled, the runner appends correlation attributes (`fabrica.agent`, `fabrica.repo`, `fabrica.run_id`, `fabrica.stage`, `fabrica.issue`, `fabrica.pr`) to `OTEL_RESOURCE_ATTRIBUTES` passed to `copilot` so LLM spans correlate directly with outer runner events.
* Pluggable runner metrics sink: the runner defines a thin metrics interface supporting three modes under `observability.metrics_sink`: `none` (default), `jsonl` (appends metric records to a configured local file), and `otlp` (exports via OTLP HTTP when an endpoint is configured).
* Standard runner metric names:
  * `fabrica.stage.duration_ms` (histogram, labels: `repo`, `stage`, `outcome`)
  * `fabrica.lock.wait_ms` and `fabrica.lock.hold_ms` (histograms, labels: `repo`, `lock_ref`)
  * `fabrica.copilot.tokens` (counter, labels: `repo`, `stage`, `model`, `token_type`)
  * `fabrica.copilot.credits` (counter, labels: `repo`, `stage`, `model`)
  * `fabrica.escalation.count` (counter, labels: `repo`, `stage`, `label`, `reason_code`)
  * `fabrica.pr.merged.count` (counter, labels: `repo`, `strategy`)

#### Additions to `.fabrica/config.yml` (`version: 1`)

All fields introduced by this ADR are optional extensions to the `version: 1` `.fabrica/config.yml` schema from [ADR 0002](./0002-issue-agent-lifecycle.md) with built-in defaults:

```yaml
# Optional extensions to .fabrica/config.yml (version: 1)
prompts:
  dir: .fabrica/prompts
  budgets:
    issue_body_bytes: 32768
    comments_bytes: 49152
    adrs_bytes: 32768
    pr_diff_bytes: 65536
    ci_logs_bytes: 49152
    total_prompt_bytes: 196608

timeouts:
  readiness_seconds: 300
  implementation_seconds: 1800
  review_seconds: 600
  feedback_seconds: 900
  ci_fix_seconds: 900
  conflict_resolution_seconds: 600
  followup_seconds: 300

observability:
  log_format: json          # json | pretty
  log_level: info           # debug | info | warn | error
  copilot_log_level: error  # none | error | warning | info | debug
  metrics_sink: none        # none | jsonl | otlp
  metrics_file: null        # Required when metrics_sink is jsonl
  extra_secret_env_vars: [] # Additional env var names to redact and pass to --secret-env-vars
```

## Alternatives considered

### Using built-in GitHub MCP tools inside Copilot CLI stages

Leaving Copilot CLI's built-in `github-mcp-server` enabled would let Copilot fetch issues, read PR diffs, and submit reviews directly. We rejected this option because it couples GitHub mutations to the Copilot CLI subscription identity (breaking per-role `GH_TOKEN` separation and branch protection rules), adds substantial tool-schema context overhead to every prompt, and prevents the outer runner from deterministically validating outputs and enforcing retry budgets before mutating GitHub state.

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

## Consequences

### Positive

* Downstream repositories can tailor stage prompts via `.fabrica/prompts/*.append.md` on `origin/main` without risking template injection, broken JSON output parsing, or PR-branch prompt tampering.
* Scrubbing `GH_TOKEN` and `GITHUB_TOKEN` from `copilot` child processes, disabling built-in MCPs, and enforcing `--deny-tool` guards cleanly enforce [ADR 0001](./0001-monorepo-structure.md) identity boundaries and [ADR 0002](./0002-issue-agent-lifecycle.md) runner ownership at the OS and CLI levels.
* Versioned per-stage JSON contracts paired with independent Git post-condition checks prevent hallucinated completion claims, contradictory code reviews, or partial mutations from reaching GitHub.
* Canonical `fabrica:attempt` and `fabrica:reset` PR comments make retry counters crash-safe, spoof-resistant, deduplicated per commit SHA, and cleanly recoverable after human intervention.
* Structured NDJSON logging, `--usage-output-file` token/credit tracking, four-layer credential redaction, and optional OTel correlation give operators transparent cost, latency, and failure visibility without mandatory infrastructure dependencies.

### Trade-offs and follow-up work

* Relying on sentinel-delimited JSON inside assistant responses requires maintaining strict schema validation and a bounded repair pass, and future Copilot CLI releases with native structured-output flags may allow simplifying extraction in a `schema_version: 2` revision.
* Reading `.fabrica/prompts/` exclusively from `origin/main` means a pull request that edits a prompt override cannot test its own modified Stage 4 review prompt on itself until merged; contributors can validate prompt changes locally via unit tests and dry-run prompt rendering in Issue #10.
* Enforcing `--deny-tool='shell(gh:*)'` across all stages means implementation or CI-fix sessions cannot run read-only `gh` commands directly; any required GitHub metadata must be supplied by the outer runner through prompt context variables.
* Copilot CLI flags referenced here (`--output-format json`, `--usage-output-file`, `--disable-builtin-mcps`, `--secret-env-vars`, `--trust-folder`, `--sync-session`) require pinning or checking a compatible minimum Copilot CLI version in the devcontainer and runner startup health check.

## Follow-up decisions

Subsequent ADRs and implementation stories will settle the remaining adjacent boundaries:

* Backlog Issue markdown schema, parser tolerance rules, and `refs/fabrica/locks/backlog` lock-lease edge cases (tracked in Issue #4)
* Outer runner implementation language, packaging format, minimum `copilot` CLI version check, and downstream repository adoption model (tracked in Issue #3)
* Concrete prompt template files, JSON Schema validators, attempt marker parser, and redacting logger implementation (tracked in Issue #10)
